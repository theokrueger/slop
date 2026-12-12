/// Presentation-only chat items. The future harness can map its event stream
/// onto these variants without changing the renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatItem {
    User(String),
    Assistant(String),
    Thinking(String),
    System(String),
    Error(String),
    ToolCall {
        name: String,
        arguments: String,
        result: String,
    },
}
