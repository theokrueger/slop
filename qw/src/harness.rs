//! Temporary harness/provider values. Replace these functions with real
//! streaming, accounting, and tool execution when the backend is implemented.

use std::fmt::Debug;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use crate::chat::{ChatItem, Timing};
use crate::providers::{self, ChatMessage, ModelChoice};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    New,
    Working,
    Compacting,
    Done,
}

impl SessionState {
    pub fn abbreviation(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Working => "work",
            Self::Compacting => "comp",
            Self::Done => "done",
        }
    }
}

/// Single-cell rotating quadrant frames; they stay inside the reserved column.
pub const SPINNER_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];

#[derive(Debug, Clone)]
pub struct Status {
    pub state: SessionState,
    pub tokens_per_second: f64,
    pub directory: String,
    pub context_used: u64,
    pub context_limit: u64,
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cache_hit_rate: Option<f64>,
    pub cache_missed_tokens: u64,
    pub cache_missed_cost: f64,
    pub model: String,
    pub thinking_level: String,
}

impl Status {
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

pub(crate) fn format_context_size(value: u64) -> String {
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
        state: SessionState::New,
        tokens_per_second: 42.8,
        directory,
        context_used: 54_000,
        context_limit: 128_000,
        cost_usd: 0.137,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_hit_rate: None,
        cache_missed_tokens: 0,
        cache_missed_cost: 0.0,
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
            "I'll look at the entry point first, then trace the UI and configuration modules."
                .into(),
        ),
        ChatItem::ToolCall {
            id: String::new(),
            is_error: false,
            name: "read".into(),
            arguments: "src/main.rs".into(),
            result: "Read 42 lines - the terminal session starts the event loop.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::Assistant(
            "The interface is split into chat, a one-line status area, and an expandable prompt. Configuration is loaded before the terminal enters raw mode."
                .into(),
        ),
        ChatItem::ToolCall {
            id: String::new(),
            is_error: false,
            name: "bash".into(),
            arguments: "cargo test".into(),
            result: "ok all tests passed".into(),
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
            id: String::new(),
            is_error: false,
            name: "edit".into(),
            arguments: "src/editor.rs".into(),
            result: "Added multiline wrapping and UTF-8 cursor regression tests.".into(),
            timing: Timing::new(100, 100),
        },
        ChatItem::ToolCall {
            id: String::new(),
            is_error: false,
            name: "bash".into(),
            arguments: "cargo test && cargo clippy --all-targets -- -D warnings".into(),
            result: "ok tests passed - lint clean".into(),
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
            id: String::new(),
            is_error: false,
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
            id: String::new(),
            is_error: false,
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
            id: String::new(),
            is_error: false,
            name: "bash".into(),
            arguments: "cargo test --quiet".into(),
            result: "ok unit tests passed - rendering regressions covered - ready for manual inspection".into(),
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamUpdate {
    Text(String),
    Thinking(String),
    Item(ChatItem),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RunMetrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub elapsed: Duration,
    pub cost_usd: f64,
}

impl RunMetrics {
    pub fn context_tokens(self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
            .saturating_add(self.output_tokens)
    }
}

/// Everything a live harness needs beyond the prompt text.
pub struct HarnessContext<'a> {
    pub prompt: &'a str,
    pub history: &'a [ChatItem],
    pub model: Option<&'a ModelChoice>,
    pub session_id: &'a str,
    pub session_file: Option<&'a Path>,
    pub cwd: &'a Path,
    pub data_dir: &'a Path,
    pub thinking_level: &'a str,
    pub system_prompt: &'a str,
}

/// Boundary between UI state and a model/tool runtime. Implementations may
/// return items immediately or start asynchronous work and return nothing.
pub trait Harness: Debug {
    fn submit(&mut self, prompt: &str) -> Vec<ChatItem>;
    fn cancel(&mut self);
    fn is_running(&self) -> bool;

    /// Context-aware entry point. Dummy/test harnesses fall back to `submit`.
    fn submit_with_context(&mut self, context: HarnessContext<'_>) -> Vec<ChatItem> {
        self.submit(context.prompt)
    }

    fn take_metrics(&mut self) -> Option<RunMetrics> {
        None
    }

    /// Return a streaming delta, if one is ready.
    fn poll_stream(&mut self) -> Option<StreamUpdate> {
        None
    }

    /// Return a completed asynchronous response, if one is ready.
    fn poll_response(&mut self) -> Option<Vec<ChatItem>> {
        None
    }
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

#[derive(Debug)]
struct LiveRun {
    items: Vec<ChatItem>,
    usage: providers::Usage,
}

#[allow(clippy::large_enum_variant)]
enum LiveEvent {
    Text(String),
    Thinking(String),
    Item(ChatItem),
    Done(LiveRun, Duration, ModelChoice),
}

const MAX_TOOL_ROUNDS: usize = 20;

#[derive(Debug, Default)]
pub struct LiveHarness {
    running: bool,
    last_metrics: Option<RunMetrics>,
    receiver: Option<Receiver<LiveEvent>>,
    pending: Option<(LiveRun, Duration, Option<ModelChoice>)>,
}

impl Harness for LiveHarness {
    fn submit(&mut self, _prompt: &str) -> Vec<ChatItem> {
        vec![ChatItem::Error {
            source: "provider".into(),
            body: "Live provider called without a model context.".into(),
            timing: Timing::new(0, 0),
        }]
    }

    fn submit_with_context(&mut self, context: HarnessContext<'_>) -> Vec<ChatItem> {
        let Some(model) = context.model else {
            return vec![ChatItem::Error {
                source: "provider".into(),
                body: "No model selected. Use /models to choose one.".into(),
                timing: Timing::new(0, 0),
            }];
        };
        let messages = history_messages(context.history);
        let model = model.clone();
        let session_id = context.session_id.to_owned();
        let session_file = context.session_file.map(Path::to_owned);
        let cwd = context.cwd.to_owned();
        let data_dir = context.data_dir.to_owned();
        let thinking_level = context.thinking_level.to_owned();
        let system_prompt = context.system_prompt.to_owned();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut messages = messages;
            let mut items = Vec::new();
            let mut usage = providers::Usage::default();
            let specifications = crate::tools::specs();
            let environment = crate::tools::ToolEnvironment {
                cwd: &cwd,
                data_dir: &data_dir,
                session_id: &session_id,
                session_file: session_file.as_deref(),
                provider: &model.provider,
                model: &model.id,
                thinking_level: &thinking_level,
            };
            for _ in 0..MAX_TOOL_ROUNDS {
                let stream_sender = sender.clone();
                let streamed = providers::complete_streaming(
                    &data_dir,
                    &model,
                    &session_id,
                    &messages,
                    &specifications,
                    if system_prompt.is_empty() {
                        None
                    } else {
                        Some(system_prompt.as_str())
                    },
                    move |event| match event {
                        providers::StreamEvent::Text(text) => {
                            let _ = stream_sender.send(LiveEvent::Text(text));
                        }
                        providers::StreamEvent::Thinking(text) => {
                            let _ = stream_sender.send(LiveEvent::Thinking(text));
                        }
                    },
                );
                match streamed {
                    Ok(completion) => {
                        usage.input_tokens += completion.usage.input_tokens;
                        usage.output_tokens += completion.usage.output_tokens;
                        usage.cache_read_tokens += completion.usage.cache_read_tokens;
                        usage.cache_write_tokens += completion.usage.cache_write_tokens;
                        if completion.tool_calls.is_empty() {
                            if !completion.thinking.trim().is_empty() {
                                items.push(ChatItem::Thinking(completion.thinking.clone()));
                            }
                            if !completion.text.trim().is_empty() {
                                items.push(ChatItem::Assistant(completion.text.clone()));
                            }
                            let elapsed = started.elapsed();
                            let _ = sender.send(LiveEvent::Done(
                                LiveRun { items, usage },
                                elapsed,
                                model,
                            ));
                            return;
                        }
                        if !completion.thinking.trim().is_empty() {
                            let _ = sender.send(LiveEvent::Item(ChatItem::Thinking(
                                completion.thinking.clone(),
                            )));
                        }
                        if !completion.text.trim().is_empty() {
                            let _ = sender.send(LiveEvent::Item(ChatItem::Assistant(
                                completion.text.clone(),
                            )));
                        }
                        messages.push(ChatMessage::assistant_tools(
                            completion.text.clone(),
                            completion.tool_calls.clone(),
                        ));
                        for call in completion.tool_calls {
                            let tool_started = Instant::now();
                            let result = crate::tools::execute(&call, &environment);
                            let elapsed = tool_started.elapsed();
                            let _ = sender.send(LiveEvent::Item(ChatItem::ToolCall {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                arguments: call.arguments.clone(),
                                result: result.output.clone(),
                                is_error: result.is_error,
                                timing: Timing::new(
                                    elapsed.as_millis() as u64,
                                    elapsed.as_millis() as u64,
                                ),
                            }));
                            messages.push(ChatMessage::tool(result.output, call.id));
                        }
                    }
                    Err(error) => {
                        items.push(ChatItem::Error {
                            source: "provider".into(),
                            body: format!("{error:#}"),
                            timing: Timing::new(0, 0),
                        });
                        let elapsed = started.elapsed();
                        let _ =
                            sender.send(LiveEvent::Done(LiveRun { items, usage }, elapsed, model));
                        return;
                    }
                }
            }
            items.push(ChatItem::Error {
                source: "provider".into(),
                body: format!("Tool loop exceeded {MAX_TOOL_ROUNDS} rounds."),
                timing: Timing::new(0, 0),
            });
            let elapsed = started.elapsed();
            let _ = sender.send(LiveEvent::Done(LiveRun { items, usage }, elapsed, model));
        });
        self.receiver = Some(receiver);
        self.running = true;
        Vec::new()
    }

    fn poll_stream(&mut self) -> Option<StreamUpdate> {
        let event = {
            let receiver = self.receiver.as_ref()?;
            receiver.try_recv()
        };
        match event {
            Ok(LiveEvent::Text(text)) => Some(StreamUpdate::Text(text)),
            Ok(LiveEvent::Thinking(text)) => Some(StreamUpdate::Thinking(text)),
            Ok(LiveEvent::Item(item)) => Some(StreamUpdate::Item(item)),
            Ok(LiveEvent::Done(run, elapsed, model)) => {
                self.pending = Some((run, elapsed, Some(model)));
                self.receiver = None;
                self.running = false;
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = Some((
                    LiveRun {
                        items: vec![ChatItem::Error {
                            source: "provider".into(),
                            body: "Provider request ended unexpectedly.".into(),
                            timing: Timing::new(0, 0),
                        }],
                        usage: providers::Usage::default(),
                    },
                    Duration::ZERO,
                    None,
                ));
                self.receiver = None;
                self.running = false;
                None
            }
        }
    }

    fn poll_response(&mut self) -> Option<Vec<ChatItem>> {
        let (run, elapsed, model) = self.pending.take()?;
        if let Some(model) = model {
            let usage = run.usage;
            let cost_usd = (usage.input_tokens as f64 * model.input_cost
                + usage.output_tokens as f64 * model.output_cost
                + usage.cache_read_tokens as f64 * model.cache_read_cost
                + usage.cache_write_tokens as f64 * model.cache_write_cost)
                / 1_000_000.0;
            self.last_metrics = Some(RunMetrics {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
                elapsed,
                cost_usd,
            });
        } else {
            self.last_metrics = None;
        }
        Some(run.items)
    }

    fn cancel(&mut self) {
        self.running = false;
        self.receiver = None;
    }

    fn is_running(&self) -> bool {
        self.running
    }

    fn take_metrics(&mut self) -> Option<RunMetrics> {
        self.last_metrics.take()
    }
}

fn history_messages(history: &[ChatItem]) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    let mut index = 0;
    while index < history.len() {
        match &history[index] {
            ChatItem::User(text) => {
                messages.push(ChatMessage::user(text.clone()));
                index += 1;
            }
            ChatItem::Assistant(text) => {
                let mut calls = Vec::new();
                let mut results = Vec::new();
                let mut next = index + 1;
                while let Some(ChatItem::ToolCall {
                    id,
                    name,
                    arguments,
                    result,
                    ..
                }) = history.get(next)
                {
                    calls.push(providers::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                    results.push((id.clone(), result.clone()));
                    next += 1;
                }
                if calls.is_empty() {
                    if !text.trim().is_empty() {
                        messages.push(ChatMessage::assistant(text.clone()));
                    }
                } else {
                    messages.push(ChatMessage::assistant_tools(text.clone(), calls));
                    for (id, result) in results {
                        messages.push(ChatMessage::tool(result, id));
                    }
                }
                index = next;
            }
            ChatItem::ToolCall {
                id,
                name,
                arguments,
                result,
                ..
            } => {
                let mut calls = vec![providers::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                }];
                let mut results = vec![(id.clone(), result.clone())];
                let mut next = index + 1;
                while let Some(ChatItem::ToolCall {
                    id,
                    name,
                    arguments,
                    result,
                    ..
                }) = history.get(next)
                {
                    calls.push(providers::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                    results.push((id.clone(), result.clone()));
                    next += 1;
                }
                messages.push(ChatMessage::assistant_tools("", calls));
                for (id, result) in results {
                    messages.push(ChatMessage::tool(result, id));
                }
                index = next;
            }
            _ => index += 1,
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spinner_frames_are_single_cell() {
        for frame in SPINNER_FRAMES {
            assert_eq!(unicode_width::UnicodeWidthStr::width(frame), 1);
        }
    }

    #[test]
    fn live_harness_requires_a_model() {
        let mut harness = LiveHarness::default();
        let responses = harness.submit_with_context(HarnessContext {
            prompt: "hi",
            history: &[ChatItem::User("hi".into())],
            model: None,
            session_id: "test",
            session_file: None,
            cwd: Path::new("."),
            data_dir: Path::new("."),
            thinking_level: "off",
            system_prompt: "",
        });
        assert!(
            matches!(responses.as_slice(), [ChatItem::Error { body, .. }] if body.contains("/models"))
        );
    }

    #[test]
    fn context_size_is_capped_at_two_significant_figures() {
        assert_eq!(format_context_size(128_000), "130k");
        assert_eq!(format_context_size(1_280_000), "1.3M");
        assert_eq!(format_context_size(54_000), "54k");
        assert_eq!(format_context_size(999), "1k");
        assert_eq!(format_context_size(42), "42");
    }
}
