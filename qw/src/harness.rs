//! Temporary harness/provider values. Replace these functions with real
//! streaming, accounting, and tool execution when the backend is implemented.

use std::fmt::Debug;

use crate::chat::{ChatItem, Timing};

#[derive(Debug, Clone)]
pub struct Status {
    pub session_status: String,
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
        session_status: "new".to_owned(),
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
        ChatItem::System {
            name: "session".into(),
            params: "mode=demo".into(),
            body: "Harness not connected; displaying dummy conversation data.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::User("Inspect the project and explain how the interface is organized.".into()),
        ChatItem::Thinking(
            "I’ll look at the entry point first, then trace the UI and configuration modules."
                .into(),
        ),
        ChatItem::ToolCall {
            name: "read".into(),
            arguments: "src/main.rs".into(),
            result: "Read 42 lines · the terminal session starts the event loop.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::Assistant(
            "The interface is split into chat, a one-line status area, and an expandable prompt. Configuration is loaded before the terminal enters raw mode."
                .into(),
        ),
        ChatItem::ToolCall {
            name: "bash".into(),
            arguments: "cargo test".into(),
            result: "✓ all tests passed".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::Assistant(
            "This conversation is dummy data. Model streaming and real tools will be connected later."
                .into(),
        ),
        ChatItem::User(
            "Add a regression test for multiline input and verify the tool output.".into(),
        ),
        ChatItem::Thinking(
            "The editor tests should cover explicit newlines, wrapped lines, and cursor placement."
                .into(),
        ),
        ChatItem::ToolCall {
            name: "edit".into(),
            arguments: "src/editor.rs".into(),
            result: "Added multiline wrapping and UTF-8 cursor regression tests.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::ToolCall {
            name: "bash".into(),
            arguments: "cargo test && cargo clippy --all-targets -- -D warnings".into(),
            result: "✓ tests passed · lint clean".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::Assistant(
            "Multiline input is covered. The prompt grows with wrapped text and the cursor remains on the correct visual row."
                .into(),
        ),
        ChatItem::User("Summarize the remaining work.".into()),
        ChatItem::Thinking(
            "Only the live provider and real tool execution remain; the presentation layer is ready."
                .into(),
        ),
        ChatItem::Assistant(
            "Next, connect the Harness trait to a provider, stream responses into ChatItem values, and replace dummy status accounting."
                .into(),
        ),
        ChatItem::User(
            "Can you walk through the rendering path in more detail? I want to understand what happens when a long response wraps across several rows and the terminal is resized."
                .into(),
        ),
        ChatItem::Thinking(
            "A useful explanation should follow one logical line from its ChatItem representation through width calculation, wrapping, viewport clipping, and finally the sticky prompt overlay."
                .into(),
        ),
        ChatItem::ToolCall {
            name: "grep".into(),
            arguments: "draw_chat|ChatScroll|sticky_user_line src".into(),
            result: "Found the renderer, anchored scroll state, and active-turn prompt tracking.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::Assistant(
            "Each logical chat line is wrapped independently so its background can fill every visual row. The layout pass records item ranges before clipping anything to the viewport.\nWhen the width changes, wrapped heights are recomputed. If you are reading older output, ChatScroll adjusts its offset to keep the same content anchored instead of jumping to the bottom. At the bottom, new output continues to follow automatically.\nIf the active user prompt has moved above the viewport, only its first line is overlaid at the top. The overlay changes when the next turn becomes active."
                .into(),
        ),
        ChatItem::User(
            "Show me a longer multiline prompt as well.\nThis second line should scroll naturally with the rest of the prompt.\nOnly the first line should remain pinned after the whole prompt moves offscreen."
                .into(),
        ),
        ChatItem::Thinking(
            "This is also a convenient place to include enough text to require several pages of scrolling. Thinking remains attached to assistant text without an extra separator, while transitions to colored items receive one normal-background spacer."
                .into(),
        ),
        ChatItem::ToolCall {
            name: "read".into(),
            arguments: "src/ui.rs:50-260".into(),
            result: "Read chat layout, full-width backgrounds, sticky prompt selection, and viewport rendering.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::Assistant(
            "The important invariant is that scrolling never changes the underlying conversation. It only changes which rendered rows are visible. Padding and sticky overlays are derived during rendering, so toggling thinking or resizing the terminal does not mutate chat items.\nKeyboard paging uses the current chat viewport height. Mouse scrolling moves exactly one row. Both operations are clamped to the available content, and a very large scroll request cannot overflow the offset.\nThis final paragraph is intentionally long to provide more material for visual inspection, wrapping checks, color checks, and sticky prompt behavior near the end of the dummy session."
                .into(),
        ),
        ChatItem::System {
            name: "checkpoint".into(),
            params: "stage=rendering".into(),
            body: "Dummy checkpoint: rendering, scrolling, editing, configuration, and external-editor resume are all represented in this session.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::ToolCall {
            name: "bash".into(),
            arguments: "cargo test --quiet".into(),
            result: "✓ unit tests passed · rendering regressions covered · ready for manual inspection".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::Assistant(
            "You can now page through several turns, resize the terminal, toggle thinking with Ctrl+T, and watch the active user prompt remain available while its response is offscreen."
                .into(),
        ),
        ChatItem::Assistant(
            r#"The same renderer also handles fenced source blocks with embedded grammars:
```rust
fn main() {
    println!("hello from Rust");
}
```
```systemverilog
module counter(input logic clk);
  logic [7:0] count;
  always_ff @(posedge clk) count <= count + 1;
endmodule
```"#
                .into(),
        ),
        ChatItem::Assistant(
            r#"Additional language samples:
```python
def greet(name: str) -> str:
    return f"Hello, {name}"
```
```lua
local function greet(name)
  return "Hello, " .. name
end
```
```bash
#!/usr/bin/env bash
set -euo pipefail
cargo test --quiet
```
```cpp
#include <iostream>
int main() {
  std::cout << "Hello from C++" << std::endl;
}
```
```toml
[package]
name = "qw"
version = "0.1.0"
```
```json
{"answer": 42, "languages": ["TOML", "JSON", "Python", "Lua"]}
```"#
                .into(),
        ),
        ChatItem::Assistant(
            r#"### Markdown presentation
Regular paragraphs support **bold**, *italic*, `inline code`, and [underlined links](https://example.com).
- Lists use accent-colored bullets.
- Ordered lists retain their numbering.
> Blockquotes use a vertical border and italic text.
---
"#
                .into(),
        ),
        ChatItem::Assistant(
            r#"Tables are laid out using their column alignment rules:
| Component | State | Tests |
|:----------|:-----:|------:|
| Editor | ready | 18 |
| Markdown | ready | 12 |
| Mermaid | enabled | 2 |
```mermaid
graph TD
    A[User prompt] --> B[Markdown parser]
    B --> C[Syntax highlighter]
    C --> D[Terminal]
```
```mermaid
sequenceDiagram
    participant U as User
    participant Q as qw
    U->>Q: prompt
    Q-->>U: rendered response
```"#
                .into(),
        ),
        ChatItem::Error {
            source: "example".into(),
            body: "Example error message for testing the error background.".into(),
            timing: Timing::new(100, 100),
        },
    ]
}

/// Boundary between UI state and a model/tool runtime. Implementations may
/// return items immediately or start asynchronous work and return nothing.
pub trait Harness: Debug {
    fn submit(&mut self, prompt: &str) -> Vec<ChatItem>;
    fn cancel(&mut self);
    fn is_running(&self) -> bool;
}

#[derive(Debug, Default)]
pub struct DummyHarness {
    running: bool,
}

impl Harness for DummyHarness {
    fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
        self.running = true;
        let response = ChatItem::Assistant(
            "Prompt received. This is a dummy response; no coding harness is connected yet.".into(),
        );
        self.running = false;
        vec![response]
    }

    fn cancel(&mut self) {
        self.running = false;
    }

    fn is_running(&self) -> bool {
        self.running
    }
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
