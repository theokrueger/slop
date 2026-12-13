//! Built-in model tools. The first tool is a pi-style bash runner.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::providers::{ToolCall, ToolSpec};

const MAX_LINES: usize = 2_000;
const MAX_BYTES: usize = 50 * 1024;
const DEFAULT_TIMEOUT_SECONDS: u64 = 120;
const DEFAULT_TIMEOUT_MILLISECONDS: u64 = DEFAULT_TIMEOUT_SECONDS * 1_000;
const MAX_TIMEOUT_MILLISECONDS: f64 = 2_147_483_647.0;

static OUTPUT_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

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

pub fn specs() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "bash",
        description: "Execute a bash command in the current working directory. Returns combined stdout and stderr, truncated to the last 2000 lines or 50KB.",
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "timeout": {
                    "type": "number",
                    "description": "Timeout in seconds (optional, defaults to 120)"
                }
            },
            "required": ["command"]
        }),
    }]
}

pub fn execute(call: &ToolCall, environment: &ToolEnvironment<'_>) -> ToolResult {
    execute_inner(call, environment, None)
}

pub(crate) fn execute_cancellable(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: &AtomicBool,
) -> ToolResult {
    execute_inner(call, environment, Some(cancelled))
}

fn execute_inner(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
) -> ToolResult {
    match call.name.as_str() {
        "bash" => bash(call, environment, cancelled),
        other => ToolResult {
            output: format!("Unknown tool: {other}"),
            is_error: true,
        },
    }
}

fn resolve_timeout(arguments: &serde_json::Value) -> std::result::Result<u64, &'static str> {
    let Some(timeout) = arguments.get("timeout") else {
        return Ok(DEFAULT_TIMEOUT_MILLISECONDS);
    };
    timeout
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(|seconds| (seconds * 1_000.0).min(MAX_TIMEOUT_MILLISECONDS) as u64)
        .ok_or("expected a positive number of seconds")
}

fn bash(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
) -> ToolResult {
    let arguments: serde_json::Value = match serde_json::from_str(&call.arguments) {
        Ok(arguments) => arguments,
        Err(error) => {
            return ToolResult {
                output: format!("bash: invalid JSON arguments: {error}"),
                is_error: true,
            };
        }
    };
    let timeout = match resolve_timeout(&arguments) {
        Ok(timeout) => timeout,
        Err(error) => {
            return ToolResult {
                output: format!("bash: invalid `timeout` argument: {error}"),
                is_error: true,
            };
        }
    };
    let Some(command) = arguments["command"].as_str() else {
        return ToolResult {
            output: "bash: missing required `command` argument".into(),
            is_error: true,
        };
    };

    let mut command_builder = Command::new("bash");
    command_builder
        .arg("-lc")
        .arg(command)
        .current_dir(environment.cwd)
        .env("PI_SESSION_ID", environment.session_id)
        .env("PI_PROVIDER", environment.provider)
        .env("PI_MODEL", environment.model)
        .env("PI_REASONING_LEVEL", environment.thinking_level)
        .env(
            "PI_SESSION_FILE",
            environment
                .session_file
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command_builder.process_group(0);
    }
    let mut child = match command_builder.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ToolResult {
                output: format!("bash: failed to start command: {error}"),
                is_error: true,
            };
        }
    };

    let stdout = child.stdout.take().map(read_stream);
    let stderr = child.stderr.take().map(read_stream);
    let started = Instant::now();
    let mut timed_out = false;
    let mut was_cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    was_cancelled = true;
                    let _ = child.kill();
                    kill_process_tree(child.id());
                    let _ = child.wait();
                    break None;
                }
                if started.elapsed() >= Duration::from_millis(timeout) {
                    timed_out = true;
                    let _ = child.kill();
                    kill_process_tree(child.id());
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                let _ = child.kill();
                kill_process_tree(child.id());
                let _ = child.wait();
                return ToolResult {
                    output: format!("bash: failed while waiting for command: {error}"),
                    is_error: true,
                };
            }
        }
    };

    let mut output = String::new();
    if let Some(handle) = stdout
        && let Ok(text) = handle.join()
    {
        output.push_str(&text);
    }
    if let Some(handle) = stderr
        && let Ok(text) = handle.join()
    {
        output.push_str(&text);
    }
    if output.is_empty() {
        output.push_str("(no output)");
    }

    let mut is_error = false;
    if was_cancelled {
        output.push_str("\n\nCommand cancelled");
        is_error = true;
    } else if timed_out {
        output.push_str(&format!(
            "\n\nCommand timed out after {} seconds",
            format_seconds(timeout)
        ));
        is_error = true;
    } else if let Some(status) = status {
        let code = status.code().unwrap_or(1);
        if code != 0 {
            output.push_str(&format!("\n\nCommand exited with code {code}"));
            is_error = true;
        }
    }

    let output = truncate_output(&output, environment.data_dir);
    ToolResult { output, is_error }
}

fn kill_process_tree(pid: u32) {
    #[cfg(unix)]
    {
        // The shell runs in its own process group, so a negative pid reaches
        // background children that still hold stdout/stderr open.
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

fn read_stream(mut stream: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn truncate_output(text: &str, data_dir: &Path) -> String {
    let lines = text.lines().count();
    if lines <= MAX_LINES && text.len() <= MAX_BYTES {
        return text.to_owned();
    }
    let path = save_full_output(text, data_dir);
    let mut start = text.len().saturating_sub(MAX_BYTES);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    let tail_lines = tail.lines().count();
    let tail = if tail_lines > MAX_LINES {
        tail.lines()
            .skip(tail_lines - MAX_LINES)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        tail.to_owned()
    };
    let shown_lines = tail.lines().count();
    let first_shown = lines.saturating_sub(shown_lines) + 1;
    match path {
        Ok(path) => format!(
            "{tail}\n\n[Showing lines {first_shown}-{lines} of {lines}. Full output: {}]",
            path.display()
        ),
        Err(error) => format!(
            "{tail}\n\n[Showing lines {first_shown}-{lines} of {lines}. Could not save full output: {error}]"
        ),
    }
}

fn save_full_output(text: &str, data_dir: &Path) -> Result<PathBuf> {
    let directory = data_dir.join("tool-output");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let process_id = std::process::id();

    for _ in 0..100 {
        let unique_id = OUTPUT_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!("{timestamp}-{process_id}-{unique_id}-bash.txt"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(text.as_bytes())
                    .with_context(|| format!("failed to write {}", path.display()))?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("failed to create {}", path.display()));
            }
        }
    }

    bail!(
        "failed to create a unique output file in {}",
        directory.display()
    )
}

fn format_seconds(milliseconds: u64) -> String {
    let seconds = milliseconds as f64 / 1000.0;
    if (seconds.fract()).abs() < f64::EPSILON {
        format!("{seconds:.0}")
    } else {
        format!("{seconds:.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_bash(directory: &Path, arguments: &str) -> ToolResult {
        let environment = ToolEnvironment {
            cwd: directory,
            data_dir: directory,
            session_id: "test",
            session_file: None,
            provider: "opencode-go",
            model: "test",
            thinking_level: "off",
        };
        execute(
            &ToolCall {
                id: "call_test".into(),
                name: "bash".into(),
                arguments: arguments.into(),
            },
            &environment,
        )
    }

    #[test]
    fn bash_runs_and_captures_output() {
        let directory = tempfile::tempdir().unwrap();
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            session_id: "test",
            session_file: None,
            provider: "opencode-go",
            model: "test",
            thinking_level: "off",
        };
        let call = ToolCall {
            id: "call_1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"printf hello"}"#.into(),
        };
        let result = execute(&call, &environment);
        assert!(!result.is_error);
        assert!(result.output.contains("hello"));
    }

    #[test]
    fn bash_reports_nonzero_exit_and_missing_arguments() {
        let directory = tempfile::tempdir().unwrap();
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            session_id: "test",
            session_file: None,
            provider: "opencode-go",
            model: "test",
            thinking_level: "off",
        };
        let failed = execute(
            &ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"exit 3"}"#.into(),
            },
            &environment,
        );
        assert!(failed.is_error);
        assert!(failed.output.contains("exited with code 3"));

        let missing = execute(
            &ToolCall {
                id: "call_2".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            },
            &environment,
        );
        assert!(missing.is_error);
        assert!(missing.output.contains("missing required"));
    }

    #[test]
    fn timeout_resolution_defaults_to_120_seconds_and_validates_values() {
        assert_eq!(DEFAULT_TIMEOUT_SECONDS, 120);
        assert_eq!(
            resolve_timeout(&json!({})),
            Ok(DEFAULT_TIMEOUT_MILLISECONDS)
        );
        assert_eq!(resolve_timeout(&json!({"timeout": 0.125})), Ok(125));
        assert_eq!(
            resolve_timeout(&json!({"timeout": 3_000_000})),
            Ok(MAX_TIMEOUT_MILLISECONDS as u64)
        );

        for timeout in [json!(0), json!(-1), json!("1"), json!(null), json!([])] {
            assert!(
                resolve_timeout(&json!({"timeout": timeout}))
                    .unwrap_err()
                    .contains("positive number")
            );
        }
    }

    #[test]
    fn bash_enforces_a_short_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let result = run_bash(
            directory.path(),
            r#"{"command":"sleep 5 & wait","timeout":0.1}"#,
        );

        assert!(result.is_error);
        assert!(
            result
                .output
                .contains("Command timed out after 0.1 seconds")
        );
    }

    #[test]
    fn bash_can_be_cancelled() {
        let directory = tempfile::tempdir().unwrap().keep();
        let call = ToolCall {
            id: "call_cancel".into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5 & wait"}"#.into(),
        };
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let thread_flag = std::sync::Arc::clone(&flag);
        let handle = std::thread::spawn(move || {
            let environment = ToolEnvironment {
                cwd: &directory,
                data_dir: &directory,
                session_id: "test",
                session_file: None,
                provider: "opencode-go",
                model: "test",
                thinking_level: "off",
            };
            execute_cancellable(&call, &environment, &thread_flag)
        });
        std::thread::sleep(Duration::from_millis(50));
        flag.store(true, Ordering::Relaxed);
        let result = handle.join().unwrap();

        assert!(result.is_error);
        assert!(result.output.contains("Command cancelled"));
    }

    #[test]
    fn bash_rejects_malformed_json_and_invalid_timeouts() {
        let directory = tempfile::tempdir().unwrap();
        let malformed = run_bash(directory.path(), "{not valid JSON");
        assert!(malformed.is_error);
        assert!(malformed.output.contains("invalid JSON arguments"));
        assert!(!malformed.output.contains("missing required"));

        for timeout in [json!(0), json!(-1), json!("1"), json!(null)] {
            let arguments = json!({
                "command": "printf should-not-run",
                "timeout": timeout,
            })
            .to_string();
            let result = run_bash(directory.path(), &arguments);
            assert!(result.is_error);
            assert!(result.output.contains("invalid `timeout` argument"));
            assert!(!result.output.contains("should-not-run"));
        }
    }

    #[test]
    fn truncation_preserves_full_output_in_unique_files() {
        let directory = tempfile::tempdir().unwrap();
        let arguments = json!({
            "command": r"printf 'start\n'; printf 'x%.0s' {1..60000}; printf '\nend\n'"
        })
        .to_string();
        let result = run_bash(directory.path(), &arguments);
        let expected = format!("start\n{}\nend\n", "x".repeat(60_000));

        assert!(!result.is_error);
        assert!(result.output.contains("[Showing lines"));
        let saved_path = result
            .output
            .split("Full output: ")
            .nth(1)
            .unwrap()
            .strip_suffix(']')
            .unwrap();
        assert_eq!(std::fs::read_to_string(saved_path).unwrap(), expected);

        let second_path = save_full_output(&expected, directory.path()).unwrap();
        assert_ne!(Path::new(saved_path), second_path);
        assert_eq!(std::fs::read_to_string(second_path).unwrap(), expected);
    }
}
