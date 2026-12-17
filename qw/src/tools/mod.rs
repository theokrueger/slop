//! Built-in model tools.

mod bash;

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::providers::{ToolCall, ToolSpec};

/// One model tool.
pub trait Tool: Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn parameters(&self) -> serde_json::Value;

    /// Whether this specific call may run concurrently with other parallel
    /// calls in the same batch. Defaults to unsafe (exclusive).
    fn parallel_safe(&self, _call: &ToolCall) -> bool {
        false
    }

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
    pub images: Vec<crate::images::ImageBlock>,
    pub is_error: bool,
}

pub struct ToolEnvironment<'a> {
    pub cwd: &'a Path,
    pub data_dir: &'a Path,
    pub session_id: &'a str,
    pub session_file: Option<&'a Path>,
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
            name: tool.name().into(),
            description: tool.description().into(),
            parameters: tool.parameters(),
        })
        .collect()
}

/// Built-in tools plus the tools of connected, enabled MCP servers.
pub fn specs_for(data_dir: &Path, cwd: &Path) -> Vec<ToolSpec> {
    let mut specifications = specs();
    specifications.extend(crate::mcp::tool_specs(data_dir, cwd));
    specifications
}

pub fn execute(call: &ToolCall, environment: &ToolEnvironment<'_>) -> ToolResult {
    execute_inner(call, environment, None, None)
}

/// Execute a batch of calls in call order, grouping consecutive parallel-safe
/// calls (up to the next unsafe call) so each parallel group runs concurrently.
pub(crate) fn execute_batch(
    calls: &[ToolCall],
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
    on_start: &dyn Fn(usize),
    on_output: &(dyn Fn(usize, &str) + Sync),
    on_complete: &mut dyn FnMut(usize, &ToolResult, Duration),
) -> Vec<(ToolResult, Duration)> {
    let mut results = Vec::with_capacity(calls.len());
    let mut start = 0;
    while start < calls.len() {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            break;
        }
        let mut end = start;
        while end < calls.len() && call_parallel_safe(&calls[end]) {
            end += 1;
        }
        if end == start {
            on_start(start);
            let (result, elapsed) = run_one(calls, start, environment, cancelled, on_output);
            on_complete(start, &result, elapsed);
            results.push((result, elapsed));
            start += 1;
        } else {
            if end - start == 1 {
                on_start(start);
                let (result, elapsed) = run_one(calls, start, environment, cancelled, on_output);
                on_complete(start, &result, elapsed);
                results.push((result, elapsed));
            } else {
                for index in start..end {
                    on_start(index);
                }
                let group = std::thread::scope(|scope| {
                    let (sender, receiver) = std::sync::mpsc::channel();
                    let handles = (start..end)
                        .map(|index| {
                            let sender = sender.clone();
                            scope.spawn(move || {
                                let (result, elapsed) =
                                    run_one(calls, index, environment, cancelled, on_output);
                                let _ = sender.send((index, result, elapsed));
                            })
                        })
                        .collect::<Vec<_>>();
                    drop(sender);
                    let mut completed: Vec<Option<(ToolResult, Duration)>> =
                        (start..end).map(|_| None).collect();
                    while let Ok((index, result, elapsed)) = receiver.recv() {
                        on_complete(index, &result, elapsed);
                        completed[index - start] = Some((result, elapsed));
                    }
                    for handle in handles {
                        let _ = handle.join();
                    }
                    completed
                        .into_iter()
                        .enumerate()
                        .map(|(offset, slot)| match slot {
                            Some(done) => done,
                            None => {
                                let value = panic_result();
                                on_complete(start + offset, &value.0, value.1);
                                value
                            }
                        })
                        .collect::<Vec<_>>()
                });
                results.extend(group);
            }
            start = end;
        }
    }
    results
}

fn call_parallel_safe(call: &ToolCall) -> bool {
    find(&call.name).is_some_and(|tool| tool.parallel_safe(call))
}

fn run_one(
    calls: &[ToolCall],
    index: usize,
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
    on_output: &(dyn Fn(usize, &str) + Sync),
) -> (ToolResult, Duration) {
    let started = Instant::now();
    let mut callback = |delta: &str| on_output(index, delta);
    let result = execute_inner(
        &calls[index],
        environment,
        Some(cancelled),
        Some(&mut callback),
    );
    (result, started.elapsed())
}

fn panic_result() -> (ToolResult, Duration) {
    (
        ToolResult {
            images: Vec::new(),
            output: "Tool panicked".into(),
            is_error: true,
        },
        Duration::ZERO,
    )
}

#[cfg(test)]
pub(crate) fn execute_cancellable(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
) -> ToolResult {
    execute_inner(call, environment, Some(cancelled), None)
}

#[cfg(test)]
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
        None if call.name.starts_with("mcp__") => {
            crate::mcp::execute_tool(&call.name, &call.arguments, environment, cancelled)
        }
        None => ToolResult {
            images: Vec::new(),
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

    fn bash_call(id: &str, command: &str, parallel: Option<bool>) -> ToolCall {
        let mut arguments = serde_json::json!({ "command": command });
        if let Some(parallel) = parallel {
            arguments["parallel"] = serde_json::json!(parallel);
        }
        ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: arguments.to_string(),
        }
    }

    fn run_batch(calls: &[ToolCall], directory: &Path) -> (Vec<(ToolResult, Duration)>, Duration) {
        let environment = ToolEnvironment {
            cwd: directory,
            data_dir: directory,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
        };
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        let results = execute_batch(
            calls,
            &environment,
            &cancelled,
            &|_| {},
            &|_, _| {},
            &mut |_, _, _| {},
        );
        (results, started.elapsed())
    }

    #[test]
    fn bash_parallel_flag_controls_parallel_safety() {
        let bash = find("bash").unwrap();
        assert_eq!(
            bash.parameters()["properties"]["parallel"]["type"],
            "boolean"
        );
        let default_call = bash_call("call", "true", None);
        assert!(!bash.parallel_safe(&default_call));
        let parallel_call = bash_call("call", "true", Some(true));
        assert!(bash.parallel_safe(&parallel_call));
    }

    #[test]
    fn parallel_bash_calls_run_concurrently_in_call_order() {
        let directory = tempfile::tempdir().unwrap();
        let calls = vec![
            bash_call("call_0", "sleep 0.5", Some(true)),
            bash_call("call_1", "sleep 0.5", Some(true)),
        ];
        let (results, elapsed) = run_batch(&calls, directory.path());
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|(result, _)| !result.is_error));
        assert!(
            elapsed < Duration::from_millis(850),
            "two 0.5s parallel calls took {elapsed:?}"
        );
    }

    #[test]
    fn bash_calls_default_to_sequential() {
        let directory = tempfile::tempdir().unwrap();
        let calls = vec![
            bash_call("call_0", "sleep 0.25", None),
            bash_call("call_1", "sleep 0.25", None),
        ];
        let (results, elapsed) = run_batch(&calls, directory.path());
        assert_eq!(results.len(), 2);
        assert!(
            elapsed >= Duration::from_millis(450),
            "default calls should serialize, took {elapsed:?}"
        );
    }

    #[test]
    fn batch_callbacks_group_parallel_runs_before_unsafe_calls() {
        let directory = tempfile::tempdir().unwrap();
        let calls = vec![
            bash_call("p0", "sleep 0.15", Some(true)),
            bash_call("p1", "true", Some(true)),
            bash_call("u", "true", None),
            bash_call("p2", "true", Some(true)),
        ];
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
        };
        let cancelled = AtomicBool::new(false);
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let start_order = std::sync::Arc::clone(&order);
        let complete_order = std::sync::Arc::clone(&order);
        execute_batch(
            &calls,
            &environment,
            &cancelled,
            &|index| start_order.lock().unwrap().push(format!("start {index}")),
            &|_, _| {},
            &mut |index, _, _| {
                complete_order.lock().unwrap().push(format!("done {index}"));
            },
        );
        let observed = order.lock().unwrap().clone();
        assert_eq!(
            observed,
            [
                "start 0", "start 1", "done 1", "done 0", "start 2", "done 2", "start 3", "done 3"
            ]
        );
    }

    #[test]
    fn unsafe_calls_barrier_later_parallel_groups() {
        let directory = tempfile::tempdir().unwrap();
        let calls = vec![
            bash_call("call_0", "sleep 0.2; touch a_done", Some(true)),
            bash_call("call_1", "sleep 0.2; touch b_done", Some(true)),
            bash_call("call_2", "sleep 0.2; touch u_done", None),
            bash_call("call_3", "test -f u_done", Some(true)),
        ];
        let (results, _) = run_batch(&calls, directory.path());
        assert_eq!(results.len(), 4);
        assert!(
            !results[3].0.is_error,
            "parallel call after an unsafe call ran before the barrier finished"
        );
    }

    #[test]
    fn unknown_tools_are_reported() {
        let environment = ToolEnvironment {
            cwd: Path::new("."),
            data_dir: Path::new("."),
            session_id: "test",
            session_file: None,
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
