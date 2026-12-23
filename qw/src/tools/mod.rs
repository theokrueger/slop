//! Built-in model tools.

pub(crate) mod bash;
pub(crate) mod output;
mod search;
pub(crate) mod view_image;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::mcp::{self, Exposure};
use crate::providers::{ChatMessage, ToolCall, ToolSpec};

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

pub static TOOLS: &[&dyn Tool] = &[&bash::Bash, &view_image::ViewImage];

pub struct ToolResult {
    pub output: String,
    pub images: Vec<crate::images::ImageBlock>,
    pub is_error: bool,
}

pub struct ToolEnvironment<'a> {
    pub cwd: &'a Path,
    pub data_dir: &'a Path,
    /// User configuration directory, currently `~/.config/qw`.
    pub config_dir: &'a Path,
    pub session_id: &'a str,
    pub session_file: Option<&'a Path>,
    pub model: &'a str,
    pub thinking_level: &'a str,
    /// Provider-neutral conversation at the time the tool runs. Subagents use
    /// this snapshot for full-history forks without mutating the parent loop.
    pub conversation: &'a [ChatMessage],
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

/// Built-in tools plus direct declarations from connected, enabled MCP servers.
/// Run-scoped discovery is handled separately by `RunTools`.
pub fn specs_for(data_dir: &Path, config_dir: &Path, cwd: &Path) -> Vec<ToolSpec> {
    let mut specifications = specs();
    specifications.extend(crate::mcp::tool_specs(data_dir, config_dir, cwd));
    specifications
}

#[derive(Clone)]
struct BashDetachContext {
    processes: crate::processes::ProcessHub,
    owner: String,
}

/// The tool declarations for one model run. Search results add declarations to
/// subsequent requests in the run without changing config or later runs.
pub(crate) struct RunTools {
    catalog: mcp::ToolCatalog,
    revealed: HashSet<String>,
    /// Model-facing names bind to an exact catalog entry and mode for each request.
    declared: HashMap<String, (usize, Exposure)>,
    search_declared: bool,
    subagents: Option<crate::subagents::AgentSurface>,
    processes: Option<crate::processes::ProcessHub>,
}

impl RunTools {
    pub(crate) fn new(data_dir: &Path, config_dir: &Path, cwd: &Path) -> Self {
        Self::from_catalog(mcp::tool_catalog(data_dir, config_dir, cwd))
    }

    fn from_catalog(catalog: mcp::ToolCatalog) -> Self {
        Self {
            catalog,
            revealed: HashSet::new(),
            declared: HashMap::new(),
            search_declared: false,
            subagents: None,
            processes: None,
        }
    }

    pub(crate) fn with_subagents(
        data_dir: &Path,
        config_dir: &Path,
        cwd: &Path,
        surface: crate::subagents::AgentSurface,
    ) -> Self {
        let mut tools = Self::new(data_dir, config_dir, cwd);
        tools.processes = Some(surface.hub.processes());
        tools.subagents = Some(surface);
        tools
    }

    pub(crate) fn with_processes(
        data_dir: &Path,
        config_dir: &Path,
        cwd: &Path,
        processes: crate::processes::ProcessHub,
    ) -> Self {
        let mut tools = Self::new(data_dir, config_dir, cwd);
        tools.processes = Some(processes);
        tools
    }

    pub(crate) fn subagents(&self) -> Option<&crate::subagents::AgentSurface> {
        self.subagents.as_ref()
    }

    pub(crate) fn specifications(&mut self, environment: &ToolEnvironment<'_>) -> Vec<ToolSpec> {
        self.declared.clear();
        self.search_declared = false;
        let mut specs = specs();
        if self.subagents.is_some() {
            specs.push(crate::subagents::SPEC.clone());
        }
        if self.processes.is_some() {
            specs.push(crate::processes::SPEC.clone());
        }
        if self.catalog.tools.is_empty() {
            return specs;
        }
        let visibility = mcp::ToolVisibility::load(environment.config_dir, environment.cwd);
        let mut revealed = Vec::new();
        for (index, tool) in self.catalog.tools.iter().enumerate() {
            let Some(exposure) = visibility.exposure(tool) else {
                continue;
            };
            if tool.exposure == Exposure::Search && exposure == Exposure::Search {
                self.search_declared = true;
            }
            let declarations = if tool.exposure == Exposure::Direct && exposure == Exposure::Direct
            {
                &mut specs
            } else if exposure != Exposure::Hidden && self.revealed.contains(&tool.spec.name) {
                &mut revealed
            } else {
                continue;
            };
            self.declared
                .insert(tool.spec.name.clone(), (index, exposure));
            declarations.push(tool.spec.clone());
        }
        if self.search_declared {
            specs.push(search::spec());
        }
        specs.extend(revealed);
        specs
    }

    fn activate_search_results(
        &mut self,
        arguments: &str,
        environment: &ToolEnvironment<'_>,
    ) -> ToolResult {
        if !self.search_declared {
            return error_result("Unknown tool: tool_search".to_owned());
        }
        let visibility = mcp::ToolVisibility::load(environment.config_dir, environment.cwd);
        let searchable = self.catalog.tools.iter().filter_map(|tool| {
            (tool.exposure == Exposure::Search
                && visibility.exposure(tool) == Some(Exposure::Search))
            .then_some(&tool.spec)
        });
        match search::find(arguments, searchable) {
            Ok(matches) => {
                self.revealed
                    .extend(matches.iter().map(|tool| tool.name.clone()));
                search::result(&matches)
            }
            Err(error) => error_result(error),
        }
    }

    /// Whether a call name resolves to the MCP catalog. Renames and prefix
    /// toggles mean an exposed name does not have to start with `mcp__`.
    fn handles_mcp(&self, name: &str) -> bool {
        self.declared.contains_key(name)
            || name.starts_with("mcp__")
            || self.catalog.tools.iter().any(|tool| tool.spec.name == name)
    }

    fn execute_mcp(
        &self,
        call: &ToolCall,
        environment: &ToolEnvironment<'_>,
        cancelled: &AtomicBool,
    ) -> ToolResult {
        if let Some(&(index, exposure)) = self.declared.get(&call.name) {
            return mcp::execute_declared_tool(
                &self.catalog.tools[index],
                exposure,
                &call.arguments,
                environment,
                Some(cancelled),
            );
        }
        let hint = if self.search_declared {
            " Use tool_search to discover available tools."
        } else {
            ""
        };
        error_result(format!(
            "MCP tool {} was not declared for this request.{hint}",
            call.name
        ))
    }
}

/// Some providers populate every property of a multi-action tool. Reject
/// misspellings against the shared schema, then let each action deserialize
/// only its own fields (including its required arguments).
pub(crate) fn parse_action(
    spec: &ToolSpec,
    actions: &[&str],
    arguments: &str,
) -> Result<(String, serde_json::Value), String> {
    let mut args: serde_json::Value =
        serde_json::from_str(arguments).map_err(|error| format!("invalid arguments: {error}"))?;
    let object = args
        .as_object_mut()
        .ok_or("invalid arguments: expected an object")?;
    let Some(serde_json::Value::String(action)) = object.remove("action") else {
        return Err("missing required `action` argument".into());
    };
    if !actions.contains(&action.as_str()) {
        return Err(format!(
            "unknown action `{action}` (expected {})",
            actions.join(", ")
        ));
    }
    let properties = &spec.parameters["properties"];
    if let Some(field) = object.keys().find(|field| properties.get(*field).is_none()) {
        return Err(format!(
            "{action}: invalid arguments: unknown field `{field}`"
        ));
    }
    Ok((action, args))
}

pub(crate) fn parse_args<T: serde::de::DeserializeOwned>(
    args: serde_json::Value,
) -> Result<T, String> {
    serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))
}

fn error_result(output: String) -> ToolResult {
    ToolResult {
        output,
        images: Vec::new(),
        is_error: true,
    }
}

pub fn execute(call: &ToolCall, environment: &ToolEnvironment<'_>) -> ToolResult {
    execute_inner(call, environment, None, None, None)
}

/// Execute a batch of calls in call order, grouping consecutive parallel-safe
/// calls (up to the next unsafe call) so each parallel group runs concurrently.
pub(crate) fn execute_batch(
    tools: &mut RunTools,
    calls: &[ToolCall],
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
    on_start: &dyn Fn(usize),
    on_output: &(dyn Fn(usize, &str) + Sync),
    on_complete: &mut dyn FnMut(usize, &ToolResult, Duration),
) -> Vec<(ToolResult, Duration)> {
    let bash_context = tools.processes.clone().map(|processes| BashDetachContext {
        processes,
        owner: tools
            .subagents
            .as_ref()
            .map_or(crate::subagents::ROOT, |surface| surface.path.as_str())
            .to_owned(),
    });
    let bash_context_ref = bash_context.as_ref();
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
            let call = &calls[start];
            let started = Instant::now();
            let (result, elapsed) = if call.name == search::NAME {
                // Results modify the revealed set, not this request's declarations.
                let result = tools.activate_search_results(&call.arguments, environment);
                (result, started.elapsed())
            } else if crate::subagents::is_tool(&call.name) {
                let result = match &tools.subagents {
                    Some(surface) => crate::subagents::execute(
                        surface,
                        &call.name,
                        &call.arguments,
                        environment,
                        Some(cancelled),
                    ),
                    None => error_result(format!("Unknown tool: {}", call.name)),
                };
                (result, started.elapsed())
            } else if crate::processes::is_tool(&call.name) {
                let owner = tools
                    .subagents
                    .as_ref()
                    .map_or(crate::subagents::ROOT, |surface| surface.path.as_str());
                let result = match &tools.processes {
                    Some(hub) => crate::processes::execute_with_owner(
                        hub,
                        owner,
                        &call.name,
                        &call.arguments,
                        environment,
                        Some(cancelled),
                    ),
                    None => error_result(format!("Unknown tool: {}", call.name)),
                };
                (result, started.elapsed())
            } else if tools.handles_mcp(&call.name) {
                let result = tools.execute_mcp(call, environment, cancelled);
                (result, started.elapsed())
            } else {
                run_one(
                    calls,
                    start,
                    environment,
                    cancelled,
                    on_output,
                    bash_context_ref,
                )
            };
            on_complete(start, &result, elapsed);
            results.push((result, elapsed));
            start += 1;
        } else {
            if end - start == 1 {
                on_start(start);
                let (result, elapsed) = run_one(
                    calls,
                    start,
                    environment,
                    cancelled,
                    on_output,
                    bash_context_ref,
                );
                on_complete(start, &result, elapsed);
                results.push((result, elapsed));
            } else {
                for index in start..end {
                    on_start(index);
                }
                let group = std::thread::scope(|scope| {
                    let (sender, receiver) = std::sync::mpsc::channel();
                    let handles = (start..end)
                        .filter_map(|index| {
                            let worker_sender = sender.clone();
                            let context = bash_context_ref;
                            let worker =
                                std::thread::Builder::new().spawn_scoped(scope, move || {
                                    let (result, elapsed) = run_one(
                                        calls,
                                        index,
                                        environment,
                                        cancelled,
                                        on_output,
                                        context,
                                    );
                                    let _ = worker_sender.send((index, result, elapsed));
                                });
                            match worker {
                                Ok(handle) => Some(handle),
                                Err(error) => {
                                    let result = error_result(format!(
                                        "Could not start tool worker: {error}"
                                    ));
                                    let _ = sender.send((index, result, Duration::ZERO));
                                    None
                                }
                            }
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
    bash_context: Option<&BashDetachContext>,
) -> (ToolResult, Duration) {
    let started = Instant::now();
    let mut callback = |delta: &str| on_output(index, delta);
    let result = execute_inner(
        &calls[index],
        environment,
        Some(cancelled),
        Some(&mut callback),
        bash_context,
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
    execute_inner(call, environment, Some(cancelled), None, None)
}

#[cfg(test)]
pub(crate) fn execute_cancellable_streaming(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
    on_output: &mut dyn FnMut(&str),
) -> ToolResult {
    execute_inner(call, environment, Some(cancelled), Some(on_output), None)
}

fn execute_inner(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
    on_output: Option<&mut dyn FnMut(&str)>,
    bash_context: Option<&BashDetachContext>,
) -> ToolResult {
    match find(&call.name) {
        Some(tool) => {
            if call.name == "bash"
                && let Some(context) = bash_context
            {
                let token = context.processes.register_detach();
                crate::tools::bash::execute_detachable(
                    call,
                    environment,
                    cancelled,
                    on_output,
                    crate::tools::bash::BashDetach {
                        hub: &context.processes,
                        owner: &context.owner,
                        token: &token,
                    },
                )
            } else {
                tool.execute(call, environment, cancelled, on_output)
            }
        }
        None => crate::mcp::execute_tool(&call.name, &call.arguments, environment, cancelled)
            .unwrap_or_else(|| error_result(format!("Unknown tool: {}", call.name))),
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
            config_dir: directory,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        let results = execute_batch(
            &mut RunTools::from_catalog(crate::mcp::ToolCatalog::default()),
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
            config_dir: directory.path(),
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        };
        let cancelled = AtomicBool::new(false);
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let start_order = std::sync::Arc::clone(&order);
        let complete_order = std::sync::Arc::clone(&order);
        execute_batch(
            &mut RunTools::from_catalog(crate::mcp::ToolCatalog::default()),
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
            config_dir: Path::new("."),
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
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
