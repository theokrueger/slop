//! Built-in model tools.

mod bash;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use crate::providers::{ToolCall, ToolSpec};

/// One model tool.
pub trait Tool: Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters(&self) -> serde_json::Value;
    fn execute(
        &self,
        call: &ToolCall,
        environment: &ToolEnvironment<'_>,
        cancelled: Option<&AtomicBool>,
        on_output: Option<&mut dyn FnMut(&str)>,
    ) -> ToolResult;
}

pub static TOOLS: &[&dyn Tool] = &[&bash::Bash];

pub struct ToolResult {
    pub output: String,
    pub is_error: bool,
}

pub struct ToolEnvironment<'a> {
    pub cwd: &'a Path,
    pub data_dir: &'a Path,
    pub session_id: &'a str,
    pub session_file: Option<&'a Path>,
    pub provider: &'a str,
    pub model: &'a str,
    pub thinking_level: &'a str,
}

pub fn find(name: &str) -> Option<&'static dyn Tool> {
    TOOLS.iter().copied().find(|tool| tool.name() == name)
}

pub fn specs() -> Vec<ToolSpec> {
    TOOLS
        .iter()
        .map(|tool| ToolSpec {
            name: tool.name(),
            description: tool.description(),
            parameters: tool.parameters(),
        })
        .collect()
}

pub fn execute(call: &ToolCall, environment: &ToolEnvironment<'_>) -> ToolResult {
    execute_inner(call, environment, None, None)
}

#[cfg(test)]
pub(crate) fn execute_cancellable(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
) -> ToolResult {
    execute_inner(call, environment, Some(cancelled), None)
}

pub(crate) fn execute_cancellable_streaming(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
    on_output: &mut dyn FnMut(&str),
) -> ToolResult {
    execute_inner(call, environment, Some(cancelled), Some(on_output))
}

fn execute_inner(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
    on_output: Option<&mut dyn FnMut(&str)>,
) -> ToolResult {
    match find(&call.name) {
        Some(tool) => tool.execute(call, environment, cancelled, on_output),
        None => ToolResult {
            output: format!("Unknown tool: {}", call.name),
            is_error: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_unique_and_described() {
        let names = TOOLS
            .iter()
            .map(|tool| tool.name())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(names.len(), TOOLS.len());
        assert!(TOOLS.iter().all(|tool| !tool.description().is_empty()));
        assert!(find("bash").is_some());
        assert!(find("missing").is_none());
    }

    #[test]
    fn unknown_tools_are_reported() {
        let environment = ToolEnvironment {
            cwd: Path::new("."),
            data_dir: Path::new("."),
            session_id: "test",
            session_file: None,
            provider: "test",
            model: "test",
            thinking_level: "off",
        };
        let result = execute(
            &ToolCall {
                id: "call".into(),
                name: "missing".into(),
                arguments: "{}".into(),
            },
            &environment,
        );
        assert!(result.is_error);
        assert_eq!(result.output, "Unknown tool: missing");
    }
}
