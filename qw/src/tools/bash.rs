//! The bash tool.

use serde_json::json;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use super::output::{OutputAccumulator, OutputStream, format_output};
use super::{Tool, ToolEnvironment, ToolResult};
use crate::processes::{DetachToken, ProcessHub};
use crate::providers::ToolCall;

#[derive(Debug)]
pub struct Bash;

impl Tool for Bash {
    fn name(&self) -> &'static str {
        "bash"
    }

    fn description(&self) -> &'static str {
        "run a bash command in the working directory. returns stdout and stderr; truncated output is saved to a file."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "shell command"
                },
                "timeout": {
                    "type": "number",
                    "description": "timeout in seconds"
                },
                "parallel": {
                    "type": "boolean",
                    "description": "whether the command can run concurrently with other calls in the batch (default false)"
                }
            },
            "required": ["command"]
        })
    }

    fn parallel_safe(&self, call: &ToolCall) -> bool {
        serde_json::from_str::<serde_json::Value>(&call.arguments)
            .ok()
            .and_then(|arguments| arguments["parallel"].as_bool())
            .unwrap_or(false)
    }

    fn execute(
        &self,
        call: &ToolCall,
        environment: &ToolEnvironment<'_>,
        cancelled: Option<&AtomicBool>,
        on_output: Option<&mut dyn FnMut(&str)>,
    ) -> ToolResult {
        bash(call, environment, cancelled, on_output)
    }
}

const MAX_TIMEOUT_MILLISECONDS: f64 = 2_147_483_647.0;
const MAX_TIMEOUT_SECONDS: f64 = MAX_TIMEOUT_MILLISECONDS / 1_000.0;
/// After the shell exits, keep reading while output still arrives, then let an
/// idle inherited stdout/stderr handle release us after 100ms.
const OUTPUT_IDLE_GRACE: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const READ_BUFFER_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timeout {
    pub(crate) duration: Duration,
    pub(crate) seconds: f64,
}

/// The timeout is optional and has no default. Invalid values are rejected
/// before anything runs instead of being clamped.
pub(crate) fn resolve_timeout(
    arguments: &serde_json::Value,
) -> std::result::Result<Option<Timeout>, String> {
    let Some(timeout) = arguments.get("timeout") else {
        return Ok(None);
    };
    let seconds = timeout
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .ok_or_else(|| "Invalid timeout: must be a finite number of seconds".to_owned())?;
    if seconds > MAX_TIMEOUT_SECONDS {
        return Err(format!(
            "Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"
        ));
    }
    Ok(Some(Timeout {
        duration: Duration::from_secs_f64(seconds),
        seconds,
    }))
}

#[derive(Clone, Copy)]
pub(crate) struct BashDetach<'a> {
    pub(crate) hub: &'a ProcessHub,
    pub(crate) owner: &'a str,
    pub(crate) token: &'a DetachToken,
}

fn bash(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
    on_output: Option<&mut dyn FnMut(&str)>,
) -> ToolResult {
    bash_with_detach(call, environment, cancelled, on_output, None)
}

pub(crate) fn execute_detachable(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
    on_output: Option<&mut dyn FnMut(&str)>,
    detach: BashDetach<'_>,
) -> ToolResult {
    bash_with_detach(call, environment, cancelled, on_output, Some(detach))
}

fn bash_with_detach(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
    on_output: Option<&mut dyn FnMut(&str)>,
    detach: Option<BashDetach<'_>>,
) -> ToolResult {
    let arguments: serde_json::Value = match serde_json::from_str(&call.arguments) {
        Ok(arguments) => arguments,
        Err(error) => {
            return ToolResult {
                images: Vec::new(),
                output: format!("bash: invalid JSON arguments: {error}"),
                is_error: true,
            };
        }
    };
    let timeout = match resolve_timeout(&arguments) {
        Ok(timeout) => timeout,
        Err(error) => {
            return ToolResult {
                images: Vec::new(),
                output: error,
                is_error: true,
            };
        }
    };
    let Some(command) = arguments["command"].as_str() else {
        return ToolResult {
            images: Vec::new(),
            output: "bash: missing required `command` argument".into(),
            is_error: true,
        };
    };

    run(command, timeout, environment, cancelled, on_output, detach)
}

pub(crate) fn shell_command(command_text: &str, environment: &ToolEnvironment<'_>) -> Command {
    let mut command_builder = Command::new(resolve_shell());
    command_builder
        .args(["-lc", "--"])
        .arg(command_text)
        .current_dir(environment.cwd)
        .env_remove("QW_SESSION_ID")
        .env_remove("QW_SESSION_FILE")
        .env_remove("QW_MODEL")
        .env_remove("QW_REASONING_LEVEL")
        .env("QW_SESSION_ID", environment.session_id)
        .env("QW_MODEL", environment.model)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(session_file) = environment.session_file {
        command_builder.env("QW_SESSION_FILE", session_file);
    }
    if !environment.thinking_level.is_empty() {
        command_builder.env("QW_REASONING_LEVEL", environment.thinking_level);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command_builder.process_group(0);
    }
    command_builder
}

struct ExitInfo {
    code: i32,
    at: Instant,
}

fn run(
    command_text: &str,
    timeout: Option<Timeout>,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
    mut on_output: Option<&mut dyn FnMut(&str)>,
    detach: Option<BashDetach<'_>>,
) -> ToolResult {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return super::error_result("Command aborted".into());
    }
    if !environment.cwd.exists() {
        return ToolResult {
            images: Vec::new(),
            output: format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                environment.cwd.display()
            ),
            is_error: true,
        };
    }

    let mut child = match shell_command(command_text, environment).spawn() {
        Ok(child) => child,
        Err(error) => {
            return ToolResult {
                images: Vec::new(),
                output: format!("bash: failed to start command: {error}"),
                is_error: true,
            };
        }
    };

    let (receiver, stream_count) = match capture_streams(&mut child) {
        Ok(streams) => streams,
        Err(error) => {
            terminate_and_wait(&mut child);
            return super::error_result(format!("bash: could not start output reader: {error}"));
        }
    };
    let started = Instant::now();
    let deadline = timeout.map(|timeout| started + timeout.duration);
    let mut output = OutputAccumulator::new(environment.data_dir);
    let mut streams_ended = 0;
    let mut exit: Option<ExitInfo> = None;
    let mut last_activity = started;
    let mut timed_out = false;
    let mut was_cancelled = false;
    let mut killed_at = None;

    loop {
        for _ in 0..STREAM_BATCH_SIZE {
            match receiver.try_recv() {
                Ok(StreamMessage::Data(stream, data)) => {
                    let decoded = output.append(stream, &data);
                    if !decoded.is_empty()
                        && let Some(on_output) = on_output.as_deref_mut()
                    {
                        on_output(&decoded);
                    }
                    last_activity = Instant::now();
                }
                Ok(StreamMessage::End) => streams_ended += 1,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    streams_ended = stream_count;
                    break;
                }
            }
        }

        if exit.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let now = Instant::now();
                    exit = Some(ExitInfo {
                        code: exit_status_code(status),
                        at: now,
                    });
                    last_activity = now;
                }
                Ok(None) => {}
                Err(error) => {
                    terminate_and_wait(&mut child);
                    return ToolResult {
                        images: Vec::new(),
                        output: format!("bash: failed while waiting for command: {error}"),
                        is_error: true,
                    };
                }
            }
        }

        let now = Instant::now();
        if exit.is_some()
            && (streams_ended >= stream_count || drain_expired(now, last_activity, killed_at))
        {
            break;
        }

        if killed_at.is_none() {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                was_cancelled = true;
                killed_at = Some(now);
                terminate(&mut child);
            } else if let Some(deadline) = deadline
                && now >= deadline
            {
                timed_out = true;
                killed_at = Some(now);
                terminate(&mut child);
            } else if let Some(detach) = detach
                && let Some(slot) = detach.hub.detach_slot(detach.token)
            {
                let snapshot = output.snapshot();
                let current = format_output(&snapshot, "");
                return match slot.adopt(crate::processes::AdoptedProcess {
                    owner: detach.owner.to_owned(),
                    command: command_text.to_owned(),
                    child,
                    receiver,
                    stream_count,
                    streams_ended,
                    output,
                    started,
                    deadline,
                    timeout,
                }) {
                    Ok(handle) => {
                        let mut message = if current.is_empty() {
                            format!("Command moved to background as `{handle}`.")
                        } else {
                            format!("{current}\n\nCommand moved to background as `{handle}`.")
                        };
                        message.push_str(&format!(
                            " Use bash_background await/output/stop with handle `{handle}`."
                        ));
                        ToolResult {
                            images: Vec::new(),
                            output: message,
                            is_error: false,
                        }
                    }
                    Err(error) => ToolResult {
                        images: Vec::new(),
                        output: format!("bash: could not move command to background: {error}"),
                        is_error: true,
                    },
                };
            }
        }

        if streams_ended >= stream_count {
            // Both pipes are closed but the shell is still running: poll for
            // its exit instead of busy-looping on a disconnected channel.
            std::thread::sleep(POLL_INTERVAL);
        } else {
            match receiver.recv_timeout(POLL_INTERVAL) {
                Ok(StreamMessage::Data(stream, data)) => {
                    let decoded = output.append(stream, &data);
                    if !decoded.is_empty()
                        && let Some(on_output) = on_output.as_deref_mut()
                    {
                        on_output(&decoded);
                    }
                    last_activity = Instant::now();
                }
                Ok(StreamMessage::End) => streams_ended += 1,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => streams_ended = stream_count,
            }
        }
    }

    if exit.is_none() {
        terminate_and_wait(&mut child);
    }
    let exit = exit.unwrap_or(ExitInfo {
        code: 1,
        at: Instant::now(),
    });

    let trailing = output.finish();
    if !trailing.is_empty()
        && let Some(on_output) = on_output
    {
        on_output(&trailing);
    }
    output.close_temp_file();
    let snapshot = output.snapshot();

    if was_cancelled {
        let text = format_output(&snapshot, "");
        return ToolResult {
            images: Vec::new(),
            output: append_status(&text, "Command aborted"),
            is_error: true,
        };
    }
    if timed_out {
        let text = format_output(&snapshot, "");
        let mut status = format!(
            "Command timed out after {} seconds",
            format_number(timeout.map_or(0.0, |timeout| timeout.seconds))
        );
        if let Some(timeout) = timeout
            && exit.at.duration_since(started) < timeout.duration
        {
            let after = round_tenths(exit.at.duration_since(started).as_secs_f64());
            status.push_str(&format!(
                ". The shell exited with code {} after {} seconds, but background processes it started kept writing output until the timeout.",
                exit.code,
                format_number(after)
            ));
        }
        return ToolResult {
            images: Vec::new(),
            output: append_status(&text, &status),
            is_error: true,
        };
    }

    let text = format_output(&snapshot, "(no output)");
    if exit.code != 0 {
        return ToolResult {
            images: Vec::new(),
            output: append_status(&text, &format!("$?={}", exit.code)),
            is_error: true,
        };
    }
    ToolResult {
        images: Vec::new(),
        output: text,
        is_error: false,
    }
}

/// A descendant outside the shell's process group may still be writing after
/// termination. Don't allow that traffic to extend a timeout or cancellation.
pub(crate) fn drain_expired(
    now: Instant,
    last_activity: Instant,
    killed_at: Option<Instant>,
) -> bool {
    now.duration_since(last_activity) >= OUTPUT_IDLE_GRACE
        || killed_at.is_some_and(|at| now.duration_since(at) >= OUTPUT_IDLE_GRACE)
}

pub(crate) enum StreamMessage {
    Data(OutputStream, Vec<u8>),
    End,
}

// Bound queued output and return to cancellation/timeout checks even if a
// command produces data faster than the supervisor can drain it.
pub(crate) const STREAM_BATCH_SIZE: usize = 32;

pub(crate) fn capture_streams(
    child: &mut Child,
) -> std::io::Result<(Receiver<StreamMessage>, usize)> {
    let (sender, receiver) = mpsc::sync_channel(STREAM_BATCH_SIZE);
    let mut stream_count = 0;
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, OutputStream::Stdout, sender.clone())?;
        stream_count += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, OutputStream::Stderr, sender.clone())?;
        stream_count += 1;
    }
    Ok((receiver, stream_count))
}

fn spawn_reader(
    mut stream: impl Read + Send + 'static,
    source: OutputStream,
    sender: SyncSender<StreamMessage>,
) -> std::io::Result<()> {
    std::thread::Builder::new().spawn(move || {
        let mut buffer = vec![0u8; READ_BUFFER_BYTES];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if sender
                        .send(StreamMessage::Data(source, buffer[..read].to_vec()))
                        .is_err()
                    {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = sender.send(StreamMessage::End);
    })?;
    Ok(())
}

pub(crate) fn terminate_and_wait(child: &mut Child) {
    terminate(child);
    let _ = child.wait();
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    kill_process_tree(child.id());
}

pub(crate) fn kill_process_tree(pid: u32) {
    #[cfg(unix)]
    {
        // The shell runs in its own process group, so a negative pid reaches
        // background children that still hold stdout/stderr open.
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg("--")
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

pub(crate) fn exit_status_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(1)
}

fn resolve_shell() -> String {
    if Path::new("/bin/bash").exists() {
        return "/bin/bash".to_owned();
    }
    if let Some(path) = find_on_path("bash") {
        return path;
    }
    "sh".to_owned()
}

fn find_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        let Ok(metadata) = candidate.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        return Some(candidate.to_string_lossy().into_owned());
    }
    None
}

fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_owned()
    } else {
        format!("{text}\n{status}")
    }
}

fn format_number(value: f64) -> String {
    format!("{value}")
}

fn round_tenths(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::output::create_output_file;
    use crate::tools::{execute, execute_cancellable, execute_cancellable_streaming};

    fn run_bash(directory: &Path, arguments: &str) -> ToolResult {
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
        execute(
            &ToolCall {
                id: "call_test".into(),
                name: "bash".into(),
                arguments: arguments.into(),
            },
            &environment,
        )
    }

    fn saved_output_path(result: &ToolResult) -> &str {
        result
            .output
            .split("Full output: ")
            .nth(1)
            .unwrap()
            .strip_suffix(']')
            .unwrap()
    }

    #[test]
    fn fresh_output_cannot_extend_a_killed_commands_drain_deadline() {
        let killed = Instant::now();
        let now = killed + OUTPUT_IDLE_GRACE;
        assert!(!drain_expired(now, now, None));
        assert!(drain_expired(now, now, Some(killed)));
        assert!(drain_expired(now, killed, None));
    }

    #[test]
    fn bash_treats_leading_hyphens_as_command_text() {
        let directory = tempfile::tempdir().unwrap();
        let result = run_bash(
            directory.path(),
            r#"{"command":"-missing 2>/dev/null; printf ok"}"#,
        );
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(result.output, "ok");
    }

    #[test]
    fn bash_runs_and_captures_output() {
        let directory = tempfile::tempdir().unwrap();
        let result = run_bash(directory.path(), r#"{"command":"printf hello"}"#);
        assert!(!result.is_error);
        assert!(result.output.contains("hello"));
    }

    #[test]
    fn bash_streams_output_chunks_before_completion() {
        let directory = tempfile::tempdir().unwrap();
        let environment = ToolEnvironment {
            cwd: directory.path(),
            data_dir: directory.path(),
            config_dir: directory.path(),
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "",
            conversation: &[],
        };
        let call = ToolCall {
            id: "call_stream".into(),
            name: "bash".into(),
            arguments: r#"{"command":"printf first; sleep 0.05; printf second"}"#.into(),
        };
        let mut chunks = Vec::new();
        let result = execute_cancellable_streaming(
            &call,
            &environment,
            &AtomicBool::new(false),
            &mut |chunk| chunks.push(chunk.to_owned()),
        );
        assert!(!result.is_error);
        assert_eq!(chunks.concat(), "firstsecond");
        assert!(
            chunks.len() >= 2,
            "expected live output chunks, got {chunks:?}"
        );
    }

    #[test]
    fn bash_reports_nonzero_exit_and_missing_arguments() {
        let directory = tempfile::tempdir().unwrap();
        let failed = run_bash(directory.path(), r#"{"command":"printf out; exit 3"}"#);
        assert!(failed.is_error);
        assert!(failed.output.contains("out"));
        assert!(failed.output.ends_with("$?=3"));

        let missing = run_bash(directory.path(), "{}");
        assert!(missing.is_error);
        assert!(missing.output.contains("missing required"));
    }

    #[test]
    fn successful_output_drops_the_trailing_newline() {
        let directory = tempfile::tempdir().unwrap();
        let result = run_bash(directory.path(), r#"{"command":"printf 'hello\n'"}"#);
        assert!(!result.is_error);
        assert_eq!(result.output, "hello");
    }

    #[test]
    fn timeout_resolution_is_optional_and_validated() {
        assert!(matches!(resolve_timeout(&json!({})), Ok(None)));

        let timeout = resolve_timeout(&json!({ "timeout": 0.125 }))
            .unwrap()
            .unwrap();
        assert_eq!(timeout.duration, Duration::from_millis(125));
        assert_eq!(timeout.seconds, 0.125);

        let timeout = resolve_timeout(&json!({ "timeout": 2_147_483.647 }))
            .unwrap()
            .unwrap();
        assert_eq!(timeout.duration.as_secs(), 2_147_483);

        assert_eq!(
            resolve_timeout(&json!({ "timeout": 2_147_483.648 })).unwrap_err(),
            "Invalid timeout: maximum is 2147483.647 seconds"
        );
        for timeout in [json!(0), json!(-1), json!("1"), json!(null), json!([])] {
            assert_eq!(
                resolve_timeout(&json!({ "timeout": timeout })).unwrap_err(),
                "Invalid timeout: must be a finite number of seconds"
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
        let directory = tempfile::tempdir().unwrap();
        let call = ToolCall {
            id: "call_cancel".into(),
            name: "bash".into(),
            arguments: r#"{"command":"sleep 5 & wait"}"#.into(),
        };
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let thread_flag = std::sync::Arc::clone(&flag);
        let handle = std::thread::spawn(move || {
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
            execute_cancellable(&call, &environment, &thread_flag)
        });
        std::thread::sleep(Duration::from_millis(50));
        flag.store(true, Ordering::Relaxed);
        let result = handle.join().unwrap();

        assert!(result.is_error);
        assert!(result.output.contains("Command aborted"));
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
            assert!(result.output.starts_with("Invalid timeout"));
            assert!(!result.output.contains("should-not-run"));
        }
    }

    #[test]
    fn truncation_keeps_the_tail_and_saves_unique_files() {
        let directory = tempfile::tempdir().unwrap();
        let arguments = json!({
            "command": r"printf 'start\n'; printf 'x%.0s' {1..60000}; printf '\nend\n'"
        })
        .to_string();
        let result = run_bash(directory.path(), &arguments);
        let expected = format!("start\n{}\nend\n", "x".repeat(60_000));

        assert!(!result.is_error);
        assert!(result.output.contains("(50.0KB limit). Full output: "));
        let saved_path = saved_output_path(&result);
        assert_eq!(std::fs::read_to_string(saved_path).unwrap(), expected);

        let second_path = create_output_file(directory.path()).unwrap().0;
        assert_ne!(Path::new(saved_path), second_path);
    }

    #[test]
    fn truncation_by_lines_reports_the_range() {
        let directory = tempfile::tempdir().unwrap();
        let result = run_bash(directory.path(), r#"{"command":"seq 1 3000"}"#);
        assert!(!result.is_error);
        assert!(
            result
                .output
                .contains("[Showing lines 1001-3000 of 3000. Full output: ")
        );
        let saved = std::fs::read_to_string(saved_output_path(&result)).unwrap();
        assert!(saved.starts_with("1\n2\n"));
        assert!(saved.ends_with("2999\n3000\n"));
    }

    #[test]
    fn truncation_keeps_the_end_of_an_overlong_line() {
        let directory = tempfile::tempdir().unwrap();
        let result = run_bash(
            directory.path(),
            r#"{"command":"printf 'x%.0s' {1..60000}"}"#,
        );
        assert!(!result.is_error);
        assert!(
            result
                .output
                .contains("[Showing last 50.0KB of line 1 (line is 58.6KB). Full output: ")
        );
        assert_eq!(
            std::fs::read_to_string(saved_output_path(&result))
                .unwrap()
                .len(),
            60_000
        );
    }
}
