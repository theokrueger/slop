//! Built-in model tools. The first tool is a pi-style bash runner.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::json;

use crate::providers::{ToolCall, ToolSpec};

const MAX_LINES: usize = 2_000;
const MAX_BYTES: usize = 50 * 1024;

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
    match call.name.as_str() {
        "bash" => bash(call, environment),
        other => ToolResult {
            output: format!("Unknown tool: {other}"),
            is_error: true,
        },
    }
}

fn bash(call: &ToolCall, environment: &ToolEnvironment<'_>) -> ToolResult {
    let arguments: serde_json::Value =
        serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
    let Some(command) = arguments["command"].as_str() else {
        return ToolResult {
            output: "bash: missing required `command` argument".into(),
            is_error: true,
        };
    };
    let timeout = arguments["timeout"]
        .as_f64()
        .filter(|seconds| *seconds > 0.0)
        .map(|seconds| (seconds * 1000.0).min(2_147_483_647.0) as u64);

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
    let status = if let Some(timeout) = timeout {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if started.elapsed() >= Duration::from_millis(timeout) {
                        timed_out = true;
                        kill_process_tree(child.id());
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    kill_process_tree(child.id());
                    let _ = child.wait();
                    return ToolResult {
                        output: format!("bash: failed while waiting for command: {error}"),
                        is_error: true,
                    };
                }
            }
        }
    } else {
        match child.wait() {
            Ok(status) => Some(status),
            Err(error) => {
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
    if timed_out {
        output.push_str(&format!(
            "\n\nCommand timed out after {} seconds",
            format_seconds(timeout.unwrap_or_default())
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
    let path = directory.join(format!(
        "{}-bash.txt",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis())
    ));
    std::fs::write(&path, text)?;
    Ok(path)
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
}
