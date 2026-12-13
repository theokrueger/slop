//! Built-in model tools. The first tool is a pi-style bash runner.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::providers::{ToolCall, ToolSpec};

const MAX_LINES: usize = 2_000;
const MAX_BYTES: usize = 50 * 1024;
const MAX_TIMEOUT_MILLISECONDS: f64 = 2_147_483_647.0;
const MAX_TIMEOUT_SECONDS: f64 = MAX_TIMEOUT_MILLISECONDS / 1_000.0;
/// After the shell exits, keep reading while output still arrives, then let an
/// idle inherited stdout/stderr handle release us (pi does the same with 100ms).
const OUTPUT_IDLE_GRACE: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const READ_BUFFER_BYTES: usize = 8 * 1024;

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
        description: "Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.",
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "timeout": {
                    "type": "number",
                    "description": "Timeout in seconds (optional, no default timeout)"
                }
            },
            "required": ["command"]
        }),
    }]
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
    match call.name.as_str() {
        "bash" => bash(call, environment, cancelled, on_output),
        other => ToolResult {
            output: format!("Unknown tool: {other}"),
            is_error: true,
        },
    }
}

#[derive(Clone, Copy, Debug)]
struct Timeout {
    duration: Duration,
    seconds: f64,
}

/// pi's timeout is optional and has no default. Invalid values are rejected
/// before anything runs instead of being clamped.
fn resolve_timeout(arguments: &serde_json::Value) -> std::result::Result<Option<Timeout>, String> {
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

fn bash(
    call: &ToolCall,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
    on_output: Option<&mut dyn FnMut(&str)>,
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
                output: error,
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

    run(command, timeout, environment, cancelled, on_output)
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
) -> ToolResult {
    if !environment.cwd.exists() {
        return ToolResult {
            output: format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                environment.cwd.display()
            ),
            is_error: true,
        };
    }

    let mut command_builder = Command::new(resolve_shell());
    command_builder
        .arg("-c")
        .arg(command_text)
        .current_dir(environment.cwd)
        .env_remove("PI_SESSION_ID")
        .env_remove("PI_SESSION_FILE")
        .env_remove("PI_PROVIDER")
        .env_remove("PI_MODEL")
        .env_remove("PI_REASONING_LEVEL")
        .env("PI_SESSION_ID", environment.session_id)
        .env("PI_PROVIDER", environment.provider)
        .env("PI_MODEL", environment.model)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(session_file) = environment.session_file {
        command_builder.env("PI_SESSION_FILE", session_file);
    }
    if !environment.thinking_level.is_empty() {
        command_builder.env("PI_REASONING_LEVEL", environment.thinking_level);
    }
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

    let (sender, receiver) = mpsc::channel();
    let mut stream_count = 0;
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, sender.clone());
        stream_count += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, sender.clone());
        stream_count += 1;
    }
    drop(sender);

    let started = Instant::now();
    let deadline = timeout.map(|timeout| started + timeout.duration);
    let mut output = OutputAccumulator::new(environment.data_dir);
    let mut streams_ended = 0;
    let mut exit: Option<ExitInfo> = None;
    let mut last_activity = started;
    let mut timed_out = false;
    let mut was_cancelled = false;
    let mut killed = false;

    loop {
        loop {
            match receiver.try_recv() {
                Ok(StreamMessage::Data(data)) => {
                    let decoded = output.append(&data);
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
                    terminate(&mut child);
                    let _ = child.wait();
                    return ToolResult {
                        output: format!("bash: failed while waiting for command: {error}"),
                        is_error: true,
                    };
                }
            }
        }

        let now = Instant::now();
        if exit.is_some()
            && (streams_ended >= stream_count
                || now.duration_since(last_activity) >= OUTPUT_IDLE_GRACE)
        {
            break;
        }

        if !killed {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                was_cancelled = true;
                killed = true;
                terminate(&mut child);
            } else if let Some(deadline) = deadline
                && now >= deadline
            {
                timed_out = true;
                killed = true;
                terminate(&mut child);
            }
        }

        if streams_ended >= stream_count {
            // Both pipes are closed but the shell is still running: poll for
            // its exit instead of busy-looping on a disconnected channel.
            std::thread::sleep(POLL_INTERVAL);
        } else {
            match receiver.recv_timeout(POLL_INTERVAL) {
                Ok(StreamMessage::Data(data)) => {
                    let decoded = output.append(&data);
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
        terminate(&mut child);
        let _ = child.wait();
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
            output: append_status(&text, &status),
            is_error: true,
        };
    }

    let text = format_output(&snapshot, "(no output)");
    if exit.code != 0 {
        return ToolResult {
            output: append_status(&text, &format!("Command exited with code {}", exit.code)),
            is_error: true,
        };
    }
    ToolResult {
        output: text,
        is_error: false,
    }
}

enum StreamMessage {
    Data(Vec<u8>),
    End,
}

fn spawn_reader(mut stream: impl Read + Send + 'static, sender: Sender<StreamMessage>) {
    std::thread::spawn(move || {
        let mut buffer = vec![0u8; READ_BUFFER_BYTES];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if sender
                        .send(StreamMessage::Data(buffer[..read].to_vec()))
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
    });
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    kill_process_tree(child.id());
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

fn exit_status_code(status: ExitStatus) -> i32 {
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
        format!("{text}\n\n{status}")
    }
}

fn format_number(value: f64) -> String {
    format!("{value}")
}

fn round_tenths(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

/// Incrementally tracks streaming output with bounded memory, keeping a
/// decoded tail for display and streaming the full output to a file when it
/// outgrows the display limits. Ported from pi's `OutputAccumulator`.
struct OutputAccumulator {
    max_lines: usize,
    max_bytes: usize,
    max_rolling_bytes: usize,
    data_dir: PathBuf,
    decoder: Utf8Decoder,
    raw_chunks: Vec<Vec<u8>>,
    tail_text: String,
    tail_bytes: usize,
    tail_starts_at_line_boundary: bool,
    total_raw_bytes: usize,
    total_decoded_bytes: usize,
    completed_lines: usize,
    total_lines: usize,
    current_line_bytes: usize,
    has_open_line: bool,
    finished: bool,
    temp_file: Option<TempOutputFile>,
    temp_file_error: Option<String>,
    temp_file_attempted: bool,
}

impl OutputAccumulator {
    fn new(data_dir: &Path) -> Self {
        Self {
            max_lines: MAX_LINES,
            max_bytes: MAX_BYTES,
            max_rolling_bytes: MAX_BYTES * 2,
            data_dir: data_dir.to_owned(),
            decoder: Utf8Decoder::default(),
            raw_chunks: Vec::new(),
            tail_text: String::new(),
            tail_bytes: 0,
            tail_starts_at_line_boundary: true,
            total_raw_bytes: 0,
            total_decoded_bytes: 0,
            completed_lines: 0,
            total_lines: 0,
            current_line_bytes: 0,
            has_open_line: false,
            finished: false,
            temp_file: None,
            temp_file_error: None,
            temp_file_attempted: false,
        }
    }

    fn append(&mut self, data: &[u8]) -> String {
        if self.finished {
            return String::new();
        }
        self.total_raw_bytes += data.len();
        let text = self.decoder.decode(data);
        self.append_decoded_text(&text);
        if self.temp_file.is_some() || self.temp_file_attempted || self.should_use_temp_file() {
            self.ensure_temp_file();
            if let Some(file) = &mut self.temp_file {
                file.write(data);
            }
        } else if !data.is_empty() {
            self.raw_chunks.push(data.to_vec());
        }
        text
    }

    fn finish(&mut self) -> String {
        if self.finished {
            return String::new();
        }
        self.finished = true;
        let text = self.decoder.finish();
        self.append_decoded_text(&text);
        if self.should_use_temp_file() {
            self.ensure_temp_file();
        }
        text
    }

    fn close_temp_file(&mut self) {
        if let Some(file) = &mut self.temp_file {
            file.close();
        }
    }

    fn snapshot(&self) -> Snapshot {
        let retained = self.retained_text();
        let mut truncation = truncate_tail(&retained, self.max_lines, self.max_bytes);
        let truncated =
            self.total_lines > self.max_lines || self.total_decoded_bytes > self.max_bytes;
        truncation.truncated = truncated;
        truncation.truncated_by = if truncated {
            truncation
                .truncated_by
                .or(Some(if self.total_decoded_bytes > self.max_bytes {
                    TruncatedBy::Bytes
                } else {
                    TruncatedBy::Lines
                }))
        } else {
            None
        };
        truncation.total_lines = self.total_lines;
        truncation.total_bytes = self.total_decoded_bytes;
        let full_output_file = match &self.temp_file {
            Some(file) => Some(file.result()),
            None => self.temp_file_error.clone().map(OutputFile::Failed),
        };
        Snapshot {
            content: truncation.content.clone(),
            truncation,
            full_output_file,
            last_line_bytes: self.current_line_bytes,
        }
    }

    fn append_decoded_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bytes = text.len();
        self.total_decoded_bytes += bytes;
        self.tail_text.push_str(text);
        self.tail_bytes += bytes;
        if self.tail_bytes > self.max_rolling_bytes * 2 {
            self.trim_tail();
        }

        let mut newlines = 0usize;
        let mut last_newline = None;
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                newlines += 1;
                last_newline = Some(index);
            }
        }
        let tail = match last_newline {
            Some(index) => &text[index + 1..],
            None => text,
        };
        if newlines == 0 {
            self.current_line_bytes += bytes;
            self.has_open_line = true;
        } else {
            self.completed_lines += newlines;
            self.current_line_bytes = tail.len();
            self.has_open_line = !tail.is_empty();
        }
        self.total_lines = self.completed_lines + usize::from(self.has_open_line);
    }

    fn trim_tail(&mut self) {
        let bytes = self.tail_text.as_bytes();
        if bytes.len() <= self.max_rolling_bytes {
            self.tail_bytes = bytes.len();
            return;
        }
        let mut start = bytes.len() - self.max_rolling_bytes;
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
        }
        if start > 0 {
            self.tail_starts_at_line_boundary = bytes[start - 1] == b'\n';
        }
        self.tail_text = String::from_utf8_lossy(&bytes[start..]).into_owned();
        self.tail_bytes = self.tail_text.len();
    }

    /// Clipping drops the partial first line of the tail. When the tail is only
    /// the end of one over-long line (plus blank lines), nothing is left, so it
    /// keeps the end of that line instead.
    fn retained_text(&self) -> String {
        let clipped = self.snapshot_text();
        if clipped.trim().is_empty() {
            self.tail_text.clone()
        } else {
            clipped
        }
    }

    fn snapshot_text(&self) -> String {
        if self.tail_starts_at_line_boundary {
            return self.tail_text.clone();
        }
        match self.tail_text.find('\n') {
            Some(index) => self.tail_text[index + 1..].to_owned(),
            None => self.tail_text.clone(),
        }
    }

    fn should_use_temp_file(&self) -> bool {
        self.total_raw_bytes > self.max_bytes
            || self.total_decoded_bytes > self.max_bytes
            || self.total_lines > self.max_lines
    }

    fn ensure_temp_file(&mut self) {
        if self.temp_file_attempted {
            return;
        }
        self.temp_file_attempted = true;
        match TempOutputFile::create(&self.data_dir) {
            Ok(mut file) => {
                for chunk in &self.raw_chunks {
                    file.write(chunk);
                }
                self.raw_chunks.clear();
                self.temp_file = Some(file);
            }
            Err(error) => {
                self.raw_chunks.clear();
                self.temp_file_error = Some(error.to_string());
            }
        }
    }
}

/// Streaming UTF-8 decoder: holds back an incomplete trailing sequence until
/// the next chunk, and replaces invalid bytes like Node's `TextDecoder`.
#[derive(Default)]
struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    fn decode(&mut self, data: &[u8]) -> String {
        self.pending.extend_from_slice(data);
        let mut text = String::new();
        let mut index = 0;
        loop {
            if index >= self.pending.len() {
                break;
            }
            match std::str::from_utf8(&self.pending[index..]) {
                Ok(valid) => {
                    text.push_str(valid);
                    index = self.pending.len();
                    break;
                }
                Err(error) => {
                    let valid_up_to = error.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) =
                            std::str::from_utf8(&self.pending[index..index + valid_up_to])
                        {
                            text.push_str(valid);
                        }
                        index += valid_up_to;
                    }
                    match error.error_len() {
                        Some(invalid) => {
                            text.push('\u{FFFD}');
                            index += invalid;
                        }
                        None => break,
                    }
                }
            }
        }
        if index > 0 {
            self.pending.drain(..index);
        }
        text
    }

    fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

enum OutputFile {
    Saved(PathBuf),
    Failed(String),
}

struct TempOutputFile {
    path: PathBuf,
    file: Option<File>,
    error: Option<String>,
}

impl TempOutputFile {
    fn create(data_dir: &Path) -> Result<Self> {
        let (path, file) = create_output_file(data_dir)?;
        Ok(Self {
            path,
            file: Some(file),
            error: None,
        })
    }

    fn write(&mut self, data: &[u8]) {
        if self.error.is_some() {
            return;
        }
        if let Some(file) = &mut self.file
            && let Err(error) = file.write_all(data)
        {
            self.fail(error.to_string());
        }
    }

    fn fail(&mut self, error: String) {
        self.file.take();
        let _ = std::fs::remove_file(&self.path);
        self.error = Some(error);
    }

    fn close(&mut self) {
        if let Some(mut file) = self.file.take()
            && let Err(error) = file.flush()
        {
            self.fail(error.to_string());
        }
    }

    fn result(&self) -> OutputFile {
        match &self.error {
            Some(error) => OutputFile::Failed(error.clone()),
            None => OutputFile::Saved(self.path.clone()),
        }
    }
}

struct Snapshot {
    content: String,
    truncation: Truncation,
    full_output_file: Option<OutputFile>,
    last_line_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TruncatedBy {
    Lines,
    Bytes,
}

struct Truncation {
    content: String,
    truncated: bool,
    truncated_by: Option<TruncatedBy>,
    total_lines: usize,
    total_bytes: usize,
    output_lines: usize,
    output_bytes: usize,
    last_line_partial: bool,
}

fn split_lines_for_counting(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&str> = content.split('\n').collect();
    if content.ends_with('\n') {
        lines.pop();
    }
    lines
}

fn is_blank_line(line: &str) -> bool {
    line.trim().is_empty()
}

/// Keep the last `max_lines` lines / `max_bytes` bytes, whichever is hit
/// first. Ported from pi's `truncateTail`, including the over-long last line
/// edge case that keeps the end of the line instead of only blank lines.
fn truncate_tail(content: &str, max_lines: usize, max_bytes: usize) -> Truncation {
    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();
    if total_lines <= max_lines && total_bytes <= max_bytes {
        return Truncation {
            content: content.to_owned(),
            truncated: false,
            truncated_by: None,
            total_lines,
            total_bytes,
            output_lines: total_lines,
            output_bytes: total_bytes,
            last_line_partial: false,
        };
    }

    let mut kept: Vec<String> = Vec::new();
    let mut output_bytes = 0usize;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;

    for line in lines.iter().rev() {
        if kept.len() >= max_lines {
            break;
        }
        let line_bytes = line.len() + usize::from(!kept.is_empty());
        if output_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            let remaining = max_bytes
                .saturating_sub(output_bytes)
                .saturating_sub(usize::from(!kept.is_empty()));
            if kept.is_empty()
                || (!is_blank_line(line)
                    && kept.iter().all(|line| is_blank_line(line))
                    && remaining > 0)
            {
                let truncated_line = truncate_string_to_bytes_from_end(line, remaining);
                output_bytes += line_bytes - line.len() + truncated_line.len();
                kept.insert(0, truncated_line);
                last_line_partial = true;
            }
            break;
        }
        kept.insert(0, (*line).to_owned());
        output_bytes += line_bytes;
    }

    if kept.len() >= max_lines && output_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    let output_content = kept.join("\n");
    let final_output_bytes = output_content.len();
    Truncation {
        content: output_content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines: kept.len(),
        output_bytes: final_output_bytes,
        last_line_partial,
    }
}

fn truncate_string_to_bytes_from_end(text: &str, max_bytes: usize) -> String {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = bytes.len() - max_bytes;
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn format_output(snapshot: &Snapshot, empty_text: &str) -> String {
    let truncation = &snapshot.truncation;
    let mut text = if snapshot.content.is_empty() {
        empty_text.to_owned()
    } else {
        snapshot.content.clone()
    };
    if !truncation.truncated {
        return text;
    }

    let full_output = match &snapshot.full_output_file {
        Some(OutputFile::Saved(path)) => format!("Full output: {}", path.display()),
        Some(OutputFile::Failed(error)) => format!("Could not save the full output: {error}"),
        None => "Full output: unavailable".to_owned(),
    };
    let start_line = truncation.total_lines - truncation.output_lines + 1;
    let end_line = truncation.total_lines;
    if truncation.last_line_partial {
        text.push_str(&format!(
            "\n\n[Showing last {} of line {} (line is {}). {}]",
            format_size(truncation.output_bytes),
            start_line,
            format_size(snapshot.last_line_bytes),
            full_output
        ));
    } else if truncation.truncated_by == Some(TruncatedBy::Lines) {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {}. {full_output}]",
            truncation.total_lines
        ));
    } else {
        text.push_str(&format!(
            "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). {full_output}]",
            truncation.total_lines,
            format_size(MAX_BYTES)
        ));
    }
    text
}

fn create_output_file(data_dir: &Path) -> Result<(PathBuf, File)> {
    let directory = data_dir.join("tool-output");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let process_id = std::process::id();

    for _ in 0..100 {
        let unique_id = OUTPUT_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!("{timestamp}-{process_id}-{unique_id}-bash.log"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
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
            session_id: "test",
            session_file: None,
            provider: "test",
            model: "test",
            thinking_level: "",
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
        let failed = run_bash(directory.path(), r#"{"command":"exit 3"}"#);
        assert!(failed.is_error);
        assert!(failed.output.contains("Command exited with code 3"));

        let missing = run_bash(directory.path(), "{}");
        assert!(missing.is_error);
        assert!(missing.output.contains("missing required"));
    }

    #[test]
    fn timeout_resolution_is_optional_and_validated_like_pi() {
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
