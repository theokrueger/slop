//! Named background shell processes exposed through the `bash_background`
//! tool. Processes run in their own process group, stream bounded output, and
//! remain addressable by handle for listing, awaiting, reading, stopping, and
//! rerunning finished commands.

use std::fmt;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::providers::ToolSpec;
use crate::tools::bash::{
    STREAM_BATCH_SIZE, StreamMessage, Timeout, capture_streams, drain_expired, exit_status_code,
    kill_process_tree, resolve_timeout, shell_command, terminate_and_wait,
};
use crate::tools::output::{OutputAccumulator, OutputStream, format_output};
use crate::tools::{ToolEnvironment, ToolResult, parse_action, parse_args};

pub(crate) const BACKGROUND_TOOL: &str = "bash_background";
const ACTIONS: [&str; 6] = ["run", "rerun", "list", "await", "stop", "output"];
pub(crate) const DEFAULT_MAX_PROCESSES: usize = 16;
const MAX_HANDLE_CHARS: usize = 32;
const DEFAULT_AWAIT_TIMEOUT_MS: i64 = 30_000;
const MAX_AWAIT_TIMEOUT_MS: i64 = 3_600_000;
const MAX_PENDING_BYTES: usize = 50 * 1024;
const MAX_PENDING_ROLLING_BYTES: usize = MAX_PENDING_BYTES * 2;
const MAX_NOTICE_CHARS: usize = 12_000;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ProcessStatus {
    Running,
    Exited,
    Stopped,
    TimedOut,
    Failed,
}

impl ProcessStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Stopped => "stopped",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
        }
    }
}

struct ProcessOutput {
    accumulator: OutputAccumulator,
    pending: String,
    pending_omitted_bytes: usize,
    final_text: Option<String>,
}

impl ProcessOutput {
    fn new(data_dir: &std::path::Path) -> Self {
        Self::from_accumulator(OutputAccumulator::new(data_dir))
    }

    fn from_accumulator(accumulator: OutputAccumulator) -> Self {
        Self {
            accumulator,
            pending: String::new(),
            pending_omitted_bytes: 0,
            final_text: None,
        }
    }

    fn append(&mut self, stream: OutputStream, data: &[u8]) {
        let decoded = self.accumulator.append(stream, data);
        self.push_pending(&decoded);
    }

    fn push_pending(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.pending.push_str(text);
        if self.pending.len() > MAX_PENDING_ROLLING_BYTES {
            self.trim_pending(MAX_PENDING_BYTES);
        }
    }

    fn trim_pending(&mut self, max_bytes: usize) {
        let bytes = self.pending.as_bytes();
        if bytes.len() <= max_bytes {
            return;
        }
        let mut start = bytes.len() - max_bytes;
        while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
            start += 1;
        }
        self.pending_omitted_bytes += start;
        self.pending = self.pending[start..].to_owned();
    }

    fn take_pending(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        self.trim_pending(MAX_PENDING_BYTES);
        let omitted = std::mem::take(&mut self.pending_omitted_bytes);
        let mut text = std::mem::take(&mut self.pending);
        if omitted > 0 {
            text = format!("[output truncated: {omitted} earlier bytes omitted]\n{text}");
        }
        text
    }

    fn finish(&mut self) {
        let trailing = self.accumulator.finish();
        self.push_pending(&trailing);
        self.accumulator.close_temp_file();
        let snapshot = self.accumulator.snapshot();
        self.final_text = Some(format_output(&snapshot, ""));
    }

    fn full_output_path(&self) -> Option<PathBuf> {
        self.accumulator.full_output_path()
    }
}

struct ProcessRecord {
    handle: String,
    owner: String,
    command: String,
    pid: u32,
    timeout: Option<Timeout>,
    status: ProcessStatus,
    exit_code: Option<i32>,
    error: Option<String>,
    started_at: Instant,
    finished_at: Option<Instant>,
    last_used: Instant,
    notified: bool,
    stop_requested: Arc<AtomicBool>,
    output: ProcessOutput,
}

impl ProcessRecord {
    fn elapsed(&self) -> Duration {
        self.finished_at.map_or_else(
            || self.started_at.elapsed(),
            |finished| finished - self.started_at,
        )
    }

    fn take_notice(&mut self) -> Option<ProcessNotice> {
        if self.notified {
            return None;
        }
        let params = match self.status {
            ProcessStatus::Exited => match self.exit_code {
                Some(0) | None => format!("{} exited", self.handle),
                Some(code) => format!("{} exited {}", self.handle, code),
            },
            ProcessStatus::TimedOut => format!("{} timed out", self.handle),
            ProcessStatus::Stopped => format!("{} stopped", self.handle),
            ProcessStatus::Failed => format!("{} failed", self.handle),
            ProcessStatus::Running => return None,
        };
        let output = self.output.final_text.as_deref().unwrap_or_default();
        let body = match &self.error {
            Some(error) if output.is_empty() => error.clone(),
            Some(error) => format!("{output}\n{error}"),
            None => output.to_owned(),
        };
        self.notified = true;
        Some(ProcessNotice {
            params,
            body: limit_tail(&body, MAX_NOTICE_CHARS),
        })
    }

    fn snapshot(&mut self) -> ProcessSnapshot {
        self.last_used = Instant::now();
        ProcessSnapshot {
            status: self.status,
            exit_code: self.exit_code,
            elapsed_ms: self.elapsed().as_millis().min(u64::MAX as u128) as u64,
            output: self.output.take_pending(),
            full_output: self.output.full_output_path(),
            error: self.error.clone(),
        }
    }
}

#[derive(Default)]
struct HubState {
    closed: bool,
    records: Vec<ProcessRecord>,
    pending_notices: Vec<ProcessNotice>,
    next_detached_id: u64,
}

#[derive(Debug, Default)]
struct DetachRegistry {
    next_id: AtomicU64,
    active: Mutex<Vec<ActiveDetach>>,
}

#[derive(Debug)]
struct ActiveDetach {
    id: u64,
    signal: Arc<AtomicBool>,
}

impl DetachRegistry {
    fn register(self: &Arc<Self>) -> DetachToken {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let signal = Arc::new(AtomicBool::new(false));
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ActiveDetach {
                id,
                signal: Arc::clone(&signal),
            });
        DetachToken {
            id,
            signal,
            registry: Arc::clone(self),
        }
    }

    fn request(&self) -> bool {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = active
            .iter_mut()
            .find(|entry| !entry.signal.load(Ordering::Relaxed))
        else {
            return false;
        };
        entry.signal.store(true, Ordering::Relaxed);
        true
    }
}

#[derive(Debug)]
pub(crate) struct DetachToken {
    id: u64,
    signal: Arc<AtomicBool>,
    registry: Arc<DetachRegistry>,
}

impl DetachToken {
    pub(crate) fn requested(&self) -> bool {
        self.signal.load(Ordering::Relaxed)
    }
}

impl Drop for DetachToken {
    fn drop(&mut self) {
        self.registry
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|entry| entry.id != self.id);
    }
}

struct Inner {
    state: Mutex<HubState>,
    changed: Condvar,
    detach: Arc<DetachRegistry>,
    max_processes: AtomicUsize,
}

/// Shared handle to the background processes of one session. Clones refer to
/// the same process table.
#[derive(Clone)]
pub struct ProcessHub {
    inner: Arc<Inner>,
}

impl fmt::Debug for ProcessHub {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessHub")
            .field("running", &self.running_count())
            .finish()
    }
}

impl Default for ProcessHub {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProcessSnapshot {
    pub(crate) status: ProcessStatus,
    pub(crate) exit_code: Option<i32>,
    pub(crate) elapsed_ms: u64,
    pub(crate) output: String,
    pub(crate) full_output: Option<PathBuf>,
    pub(crate) error: Option<String>,
}

pub(crate) struct ProcessNotice {
    pub(crate) params: String,
    pub(crate) body: String,
}

pub(crate) struct AwaitOutcome {
    pub(crate) snapshot: ProcessSnapshot,
    pub(crate) timed_out: bool,
}

pub(crate) struct StopOutcome {
    pub(crate) previous_status: ProcessStatus,
    pub(crate) snapshot: ProcessSnapshot,
}

#[derive(Debug)]
struct ExitInfo {
    code: i32,
}

enum StartRequest {
    Run {
        owner: String,
        command: String,
        timeout: Option<Timeout>,
    },
    Rerun,
}

/// Hold the table lock from capacity check through handoff. A concurrent
/// launch must not take the slot after the foreground tool gives up its child.
pub(crate) struct DetachSlot<'a> {
    hub: &'a ProcessHub,
    state: MutexGuard<'a, HubState>,
    max_processes: usize,
}

pub(crate) struct AdoptedProcess {
    pub(crate) owner: String,
    pub(crate) command: String,
    pub(crate) child: Child,
    pub(crate) receiver: Receiver<StreamMessage>,
    pub(crate) stream_count: usize,
    pub(crate) streams_ended: usize,
    pub(crate) output: OutputAccumulator,
    pub(crate) started: Instant,
    pub(crate) deadline: Option<Instant>,
    pub(crate) timeout: Option<Timeout>,
}

// If spawning the supervisor fails, Rust drops its closure without calling it.
// Dropping a bare Child neither terminates nor reaps it.
struct PendingChild(Option<Child>);

impl PendingChild {
    fn into_child(mut self) -> Child {
        self.0.take().expect("pending child")
    }
}

impl Drop for PendingChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            terminate_and_wait(child);
        }
    }
}

struct AdoptedChannel {
    receiver: Receiver<StreamMessage>,
    stream_count: usize,
    streams_ended: usize,
    started: Instant,
    deadline: Option<Instant>,
}

#[derive(Debug, Clone)]
pub(crate) struct ProcessInfo {
    pub(crate) handle: String,
    pub(crate) owner: String,
    pub(crate) status: ProcessStatus,
    pub(crate) elapsed: Duration,
    pub(crate) timeout: Option<Duration>,
}

pub(crate) struct ProcessStatusView {
    pub(crate) processes: Vec<ProcessInfo>,
    pub(crate) running: usize,
    pub(crate) exited: usize,
    pub(crate) stopped: usize,
    pub(crate) timed_out: usize,
    pub(crate) failed: usize,
    pub(crate) max: usize,
}

impl ProcessHub {
    pub fn new() -> Self {
        Self::with_max_processes(DEFAULT_MAX_PROCESSES)
    }

    pub fn with_max_processes(max_processes: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(HubState::default()),
                changed: Condvar::new(),
                detach: Arc::new(DetachRegistry::default()),
                max_processes: AtomicUsize::new(max_processes),
            }),
        }
    }

    pub(crate) fn set_max_processes(&self, max_processes: usize) {
        self.inner
            .max_processes
            .store(max_processes, Ordering::Relaxed);
    }

    pub(crate) fn max_processes(&self) -> usize {
        self.inner.max_processes.load(Ordering::Relaxed)
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn running_count(&self) -> usize {
        let state = self.lock();
        if state.closed {
            return 0;
        }
        state
            .records
            .iter()
            .filter(|record| record.status == ProcessStatus::Running)
            .count()
    }

    pub(crate) fn register_detach(&self) -> DetachToken {
        DetachRegistry::register(&self.inner.detach)
    }

    /// Convert the next running foreground bash tool call into a background
    /// process. Returns false when no detachable bash call is running.
    pub(crate) fn request_detach(&self) -> bool {
        self.inner.detach.request()
    }

    fn ensure_capacity(state: &HubState, max_processes: usize) -> Result<(), String> {
        let running = state
            .records
            .iter()
            .filter(|record| record.status == ProcessStatus::Running)
            .count();
        if running >= max_processes {
            return Err(format!(
                "No free background process slots ({running} processes are already running). Stop one first."
            ));
        }
        Ok(())
    }

    // Only discard history after the new supervisor has started successfully.
    // A live configuration change can lower the limit by more than one slot.
    fn prune_finished(state: &mut HubState, max_processes: usize) {
        while state.records.len() > max_processes {
            let Some(index) = state
                .records
                .iter()
                .enumerate()
                .filter(|(_, record)| record.status != ProcessStatus::Running)
                .min_by_key(|(_, record)| record.last_used)
                .map(|(index, _)| index)
            else {
                break;
            };
            if let Some(notice) = state.records.remove(index).take_notice() {
                state.pending_notices.push(notice);
            }
        }
    }

    /// Stop every tracked process and discard the table.
    pub(crate) fn shutdown(&self) {
        let pids = {
            let mut state = self.lock();
            if state.closed {
                return;
            }
            state.closed = true;
            state
                .records
                .iter()
                .filter(|record| record.status == ProcessStatus::Running)
                .map(|record| {
                    record.stop_requested.store(true, Ordering::Relaxed);
                    record.pid
                })
                .collect::<Vec<_>>()
        };
        for pid in pids {
            kill_process_tree(pid);
        }
        let mut state = self.lock();
        state.records.clear();
        state.pending_notices.clear();
        drop(state);
        self.inner.changed.notify_all();
    }

    pub(crate) fn status_view(&self) -> ProcessStatusView {
        let state = self.lock();
        let mut view = ProcessStatusView {
            processes: Vec::new(),
            running: 0,
            exited: 0,
            stopped: 0,
            timed_out: 0,
            failed: 0,
            max: self.max_processes(),
        };
        if state.closed {
            return view;
        }
        for record in &state.records {
            match record.status {
                ProcessStatus::Running => view.running += 1,
                ProcessStatus::Exited => view.exited += 1,
                ProcessStatus::Stopped => view.stopped += 1,
                ProcessStatus::TimedOut => view.timed_out += 1,
                ProcessStatus::Failed => view.failed += 1,
            }
            view.processes.push(ProcessInfo {
                handle: record.handle.clone(),
                owner: record.owner.clone(),
                status: record.status,
                elapsed: record.elapsed(),
                timeout: record.timeout.map(|timeout| timeout.duration),
            });
        }
        view
    }

    /// Finished-process notices for the main chat, each produced once.
    pub(crate) fn take_notices(&self) -> Vec<ProcessNotice> {
        let mut state = self.lock();
        if state.closed {
            return Vec::new();
        }
        let mut notices = std::mem::take(&mut state.pending_notices);
        notices.extend(
            state
                .records
                .iter_mut()
                .filter_map(ProcessRecord::take_notice),
        );
        notices
    }

    fn start(
        &self,
        handle: &str,
        request: StartRequest,
        environment: &ToolEnvironment<'_>,
    ) -> Result<(), String> {
        if !environment.cwd.exists() {
            return Err(format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                environment.cwd.display()
            ));
        }
        let mut state = self.lock();
        if state.closed {
            return Err("Background processes were shut down.".into());
        }
        // Resolve and replace the handle under one lock. Two concurrent
        // reruns must never both launch the same finished process.
        let existing = state
            .records
            .iter()
            .position(|record| record.handle == handle);
        let (owner, command, timeout) = match request {
            StartRequest::Run {
                owner,
                command,
                timeout,
            } => {
                if existing.is_some() {
                    return Err(format!(
                        "Process {handle} already exists. Use a different handle or rerun it after it finishes."
                    ));
                }
                (owner, command, timeout)
            }
            StartRequest::Rerun => {
                let index = existing.ok_or_else(|| format!("Process {handle} was not found."))?;
                let previous = &state.records[index];
                if previous.status == ProcessStatus::Running {
                    return Err(format!(
                        "Process {handle} is still running. Await or stop it before rerunning."
                    ));
                }
                (
                    previous.owner.clone(),
                    previous.command.clone(),
                    previous.timeout,
                )
            }
        };
        let max_processes = self.max_processes();
        Self::ensure_capacity(&state, max_processes)?;
        let child = shell_command(&command, environment)
            .spawn()
            .map_err(|error| format!("failed to start command: {error}"))?;
        let pid = child.id();
        let stop_requested = Arc::new(AtomicBool::new(false));
        let record = ProcessRecord {
            handle: handle.to_owned(),
            owner,
            command,
            pid,
            timeout,
            status: ProcessStatus::Running,
            exit_code: None,
            error: None,
            started_at: Instant::now(),
            finished_at: None,
            last_used: Instant::now(),
            notified: false,
            stop_requested: Arc::clone(&stop_requested),
            output: ProcessOutput::new(environment.data_dir),
        };
        let hub = self.clone();
        let thread_handle = handle.to_owned();
        let pending = PendingChild(Some(child));
        std::thread::Builder::new()
            .name(format!("qw-bg-{thread_handle}"))
            .spawn(move || {
                hub.supervise(
                    thread_handle,
                    pending.into_child(),
                    stop_requested,
                    timeout,
                    None,
                )
            })
            .map_err(|error| format!("could not start background supervisor: {error}"))?;
        // Keep the old result on launch failure, and don't lose a completion
        // notice if the UI hasn't polled since the previous run finished.
        if let Some(index) = existing {
            if let Some(notice) = state.records[index].take_notice() {
                state.pending_notices.push(notice);
            }
            state.records[index] = record;
        } else {
            state.records.push(record);
        }
        Self::prune_finished(&mut state, max_processes);
        Ok(())
    }

    pub(crate) fn detach_slot(&self, token: &DetachToken) -> Option<DetachSlot<'_>> {
        if !token.requested() {
            return None;
        }
        let state = self.lock();
        let max_processes = self.max_processes();
        if state.closed || Self::ensure_capacity(&state, max_processes).is_err() {
            // Ctrl+B is a request to move the command, not to abort it. Leave
            // it in the foreground and allow another request once a slot frees.
            token.signal.store(false, Ordering::Relaxed);
            return None;
        }
        Some(DetachSlot {
            hub: self,
            state,
            max_processes,
        })
    }
}

impl DetachSlot<'_> {
    pub(crate) fn adopt(self, adopted: AdoptedProcess) -> Result<String, String> {
        let Self {
            hub,
            mut state,
            max_processes,
        } = self;
        let AdoptedProcess {
            owner,
            command,
            child,
            receiver,
            stream_count,
            streams_ended,
            output,
            started,
            deadline,
            timeout,
        } = adopted;
        let pid = child.id();
        let handle = loop {
            let id = state.next_detached_id.saturating_add(1);
            state.next_detached_id = id;
            let candidate = format!("bash_{id}");
            if !state
                .records
                .iter()
                .any(|record| record.handle == candidate)
            {
                break candidate;
            }
        };
        let stop_requested = Arc::new(AtomicBool::new(false));
        let record = ProcessRecord {
            handle: handle.clone(),
            owner,
            command,
            pid,
            timeout,
            status: ProcessStatus::Running,
            exit_code: None,
            error: None,
            started_at: started,
            finished_at: None,
            last_used: Instant::now(),
            notified: false,
            stop_requested: Arc::clone(&stop_requested),
            output: ProcessOutput::from_accumulator(output),
        };
        let hub = hub.clone();
        let thread_handle = handle.clone();
        let pending = PendingChild(Some(child));
        std::thread::Builder::new()
            .name(format!("qw-bg-{thread_handle}"))
            .spawn(move || {
                hub.supervise(
                    thread_handle,
                    pending.into_child(),
                    stop_requested,
                    timeout,
                    Some(AdoptedChannel {
                        receiver,
                        stream_count,
                        streams_ended,
                        started,
                        deadline,
                    }),
                )
            })
            .map_err(|error| format!("could not start background supervisor: {error}"))?;
        state.records.push(record);
        ProcessHub::prune_finished(&mut state, max_processes);
        Ok(handle)
    }
}

impl ProcessHub {
    fn supervise(
        &self,
        handle: String,
        mut child: Child,
        stop_requested: Arc<AtomicBool>,
        timeout: Option<Timeout>,
        adopted: Option<AdoptedChannel>,
    ) {
        let (receiver, stream_count, mut streams_ended, started, deadline) = match adopted {
            Some(adopted) => (
                adopted.receiver,
                adopted.stream_count,
                adopted.streams_ended,
                adopted.started,
                adopted.deadline,
            ),
            None => {
                let (receiver, stream_count) = match capture_streams(&mut child) {
                    Ok(streams) => streams,
                    Err(error) => {
                        terminate_and_wait(&mut child);
                        self.finish_process(
                            &handle,
                            ProcessStatus::Failed,
                            None,
                            Some(format!("could not start output reader: {error}")),
                        );
                        return;
                    }
                };
                let started = Instant::now();
                let deadline = timeout.map(|timeout| started + timeout.duration);
                (receiver, stream_count, 0, started, deadline)
            }
        };

        let pid = child.id();
        let mut exit: Option<ExitInfo> = None;
        let mut last_activity = started;
        let mut timed_out = false;
        let mut killed_at = None;

        loop {
            for _ in 0..STREAM_BATCH_SIZE {
                match receiver.try_recv() {
                    Ok(StreamMessage::Data(stream, data)) => {
                        self.append_output(&handle, stream, &data);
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
                        });
                        last_activity = now;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.finish_process(
                            &handle,
                            ProcessStatus::Failed,
                            None,
                            Some(format!("failed while waiting for command: {error}")),
                        );
                        terminate_and_wait(&mut child);
                        return;
                    }
                }
            }
            let now = Instant::now();
            if exit.is_some()
                && (streams_ended >= stream_count || drain_expired(now, last_activity, killed_at))
            {
                break;
            }
            // Descendants can keep writing after the shell exits. The timeout
            // and stop request still apply to the entire process group.
            if killed_at.is_none() {
                timed_out = deadline.is_some_and(|deadline| now >= deadline);
                if timed_out || stop_requested.load(Ordering::Relaxed) {
                    killed_at = Some(now);
                    kill_process_tree(pid);
                    let _ = child.kill();
                }
            }
            if streams_ended >= stream_count {
                std::thread::sleep(POLL_INTERVAL);
            } else {
                match receiver.recv_timeout(POLL_INTERVAL) {
                    Ok(StreamMessage::Data(stream, data)) => {
                        self.append_output(&handle, stream, &data);
                        last_activity = Instant::now();
                    }
                    Ok(StreamMessage::End) => streams_ended += 1,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => streams_ended = stream_count,
                }
            }
        }

        let code = exit.as_ref().map_or_else(
            || {
                kill_process_tree(pid);
                let _ = child.kill();
                let _ = child.wait();
                -1
            },
            |exit| exit.code,
        );
        if streams_ended < stream_count && killed_at.is_none() {
            // The shell exited but descendants kept inherited pipes open.
            // Close the process group so the reader threads finish.
            kill_process_tree(pid);
        }
        // Bound the final drain too: an escaped writer can keep refilling it.
        for _ in 0..STREAM_BATCH_SIZE {
            match receiver.try_recv() {
                Ok(StreamMessage::Data(stream, data)) => self.append_output(&handle, stream, &data),
                Ok(StreamMessage::End) => {}
                Err(_) => break,
            }
        }
        let status = if timed_out {
            ProcessStatus::TimedOut
        } else if stop_requested.load(Ordering::Relaxed) {
            ProcessStatus::Stopped
        } else {
            ProcessStatus::Exited
        };
        let error = if timed_out {
            timeout.map(|timeout| format!("Command timed out after {} seconds", timeout.seconds))
        } else {
            None
        };
        self.finish_process(&handle, status, Some(code), error);
    }

    fn append_output(&self, handle: &str, stream: OutputStream, data: &[u8]) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        if let Some(record) = state
            .records
            .iter_mut()
            .find(|record| record.handle == handle)
        {
            record.output.append(stream, data);
        }
    }

    fn finish_process(
        &self,
        handle: &str,
        status: ProcessStatus,
        exit_code: Option<i32>,
        error: Option<String>,
    ) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let Some(record) = state
            .records
            .iter_mut()
            .find(|record| record.handle == handle)
        else {
            return;
        };
        record.output.finish();
        record.status = status;
        record.exit_code = exit_code;
        record.error = error;
        record.finished_at = Some(Instant::now());
        record.last_used = Instant::now();
        drop(state);
        self.inner.changed.notify_all();
    }

    fn list_value(&self, handle_prefix: Option<&str>) -> Value {
        let mut state = self.lock();
        if state.closed {
            return json!({ "processes": [] });
        }
        let prefix = handle_prefix
            .map(str::trim)
            .filter(|prefix| !prefix.is_empty());
        let now = Instant::now();
        let mut processes = Vec::new();
        for record in &mut state.records {
            if prefix.is_some_and(|prefix| !record.handle.starts_with(prefix)) {
                continue;
            }
            record.last_used = now;
            processes.push(json!({
                "handle": record.handle,
                "status": record.status.label(),
                "exit_code": record.exit_code,
                "command": record.command,
                "elapsed_ms": record.elapsed().as_millis().min(u64::MAX as u128) as u64,
                "pid": record.pid,
            }));
        }
        json!({ "processes": processes })
    }

    fn await_process(
        &self,
        handle: &str,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<AwaitOutcome, String> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        // A rerun can replace the record while the condition variable
        // releases the lock. Never consume output from a different run.
        let mut run = None;
        loop {
            if state.closed {
                return Err("Background processes were shut down.".into());
            }
            if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
                return Err("Await was cancelled.".into());
            }
            let Some(record) = state
                .records
                .iter_mut()
                .find(|record| record.handle == handle)
            else {
                return Err(format!("Process {handle} was not found."));
            };
            let token = run.get_or_insert_with(|| Arc::clone(&record.stop_requested));
            if !Arc::ptr_eq(token, &record.stop_requested) {
                return Err(format!("Process {handle} was replaced while awaiting it."));
            }
            if record.status != ProcessStatus::Running {
                return Ok(AwaitOutcome {
                    snapshot: record.snapshot(),
                    timed_out: false,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(AwaitOutcome {
                    snapshot: record.snapshot(),
                    timed_out: true,
                });
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            let (next, _) = self
                .inner
                .changed
                .wait_timeout(state, wait)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }

    fn read_output(&self, handle: &str) -> Result<ProcessSnapshot, String> {
        let mut state = self.lock();
        if state.closed {
            return Err("Background processes were shut down.".into());
        }
        let Some(record) = state
            .records
            .iter_mut()
            .find(|record| record.handle == handle)
        else {
            return Err(format!("Process {handle} was not found."));
        };
        Ok(record.snapshot())
    }

    fn stop(&self, handle: &str) -> Result<StopOutcome, String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut state = self.lock();
        if state.closed {
            return Err("Background processes were shut down.".into());
        }
        let Some(record) = state
            .records
            .iter_mut()
            .find(|record| record.handle == handle)
        else {
            return Err(format!("Process {handle} was not found."));
        };
        let previous_status = record.status;
        if previous_status != ProcessStatus::Running {
            return Ok(StopOutcome {
                previous_status,
                snapshot: record.snapshot(),
            });
        }
        record.stop_requested.store(true, Ordering::Relaxed);
        let run = Arc::clone(&record.stop_requested);
        let pid = record.pid;
        drop(state);
        kill_process_tree(pid);
        let mut state = self.lock();
        loop {
            if state.closed {
                return Err("Background processes were shut down.".into());
            }
            let Some(record) = state
                .records
                .iter_mut()
                .find(|record| record.handle == handle)
            else {
                return Err(format!("Process {handle} was not found."));
            };
            if !Arc::ptr_eq(&run, &record.stop_requested) {
                return Err(format!("Process {handle} was replaced while stopping it."));
            }
            if record.status != ProcessStatus::Running || Instant::now() >= deadline {
                record.notified = record.status != ProcessStatus::Running;
                return Ok(StopOutcome {
                    previous_status,
                    snapshot: record.snapshot(),
                });
            }
            let (next, _) = self
                .inner
                .changed
                .wait_timeout(state, Duration::from_millis(50))
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }
}

pub(crate) fn is_tool(name: &str) -> bool {
    name == BACKGROUND_TOOL
}

/// The single background-process tool schema, kept stable for prompt caching.
pub(crate) static SPEC: LazyLock<ToolSpec> = LazyLock::new(|| {
    ToolSpec {
        name: BACKGROUND_TOOL.into(),
        description: "manage named background bash processes (`run`, `rerun`, `list`, `await`, `output`, `stop`).".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ACTIONS,
                    "description": "operation to perform"
                },
                "handle": {"type": "string", "description": "process handle; run: new name (1-32 lowercase letters, digits, underscores, hyphens)"},
                "command": {"type": "string", "description": "run: shell command"},
                "timeout": {"type": "number", "description": "run: timeout in seconds"},
                "timeout_ms": {"type": "integer", "description": "await: timeout in milliseconds (default 30000, max 3600000)"},
                "handle_prefix": {"type": "string", "description": "list: handle prefix filter"}
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    }
});

#[cfg(test)]
pub(crate) fn execute(
    hub: &ProcessHub,
    name: &str,
    arguments: &str,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
) -> ToolResult {
    execute_with_owner(
        hub,
        crate::subagents::ROOT,
        name,
        arguments,
        environment,
        cancelled,
    )
}

pub(crate) fn execute_with_owner(
    hub: &ProcessHub,
    owner: &str,
    name: &str,
    arguments: &str,
    environment: &ToolEnvironment<'_>,
    cancelled: Option<&AtomicBool>,
) -> ToolResult {
    if name != BACKGROUND_TOOL {
        return failure(format!("Unknown tool: {name}"));
    }
    let (action, args) = match parse_action(&SPEC, &ACTIONS, arguments) {
        Ok(parsed) => parsed,
        Err(error) => return failure(format!("{name}: {error}")),
    };
    if matches!(action.as_str(), "run" | "rerun")
        && cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return failure(format!("{name} {action}: Command aborted"));
    }
    let result = match action.as_str() {
        "run" => run_tool(hub, owner, args, environment),
        "rerun" => rerun_tool(hub, args, environment),
        "list" => list_tool(hub, args),
        "await" => await_tool(hub, args, cancelled),
        "stop" => stop_tool(hub, args),
        "output" => output_tool(hub, args),
        _ => unreachable!("validated action"),
    };
    result.unwrap_or_else(|message| failure(format!("{BACKGROUND_TOOL} {action}: {message}")))
}

fn validate_handle(raw: &str) -> Result<String, String> {
    let handle = raw.trim();
    if handle.is_empty()
        || handle.len() > MAX_HANDLE_CHARS
        || !handle
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
    {
        return Err(format!(
            "handle must be 1-{MAX_HANDLE_CHARS} lowercase letters, digits, underscores, or hyphens"
        ));
    }
    Ok(handle.to_owned())
}

fn run_tool(
    hub: &ProcessHub,
    owner: &str,
    args: Value,
    environment: &ToolEnvironment<'_>,
) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        handle: String,
        command: String,
    }

    let timeout = resolve_timeout(&args)?;
    let Args { handle, command } = parse_args(args)?;
    let handle = validate_handle(&handle)?;
    if command.trim().is_empty() {
        return Err("`command` must not be empty".into());
    }
    hub.start(
        &handle,
        StartRequest::Run {
            owner: owner.to_owned(),
            command,
            timeout,
        },
        environment,
    )?;
    Ok(ok(json!({
        "handle": handle,
        "status": "running"
    })))
}

fn rerun_tool(
    hub: &ProcessHub,
    args: Value,
    environment: &ToolEnvironment<'_>,
) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        handle: String,
    }

    let args: Args = parse_args(args)?;
    let handle = validate_handle(&args.handle)?;
    hub.start(&handle, StartRequest::Rerun, environment)?;
    Ok(ok(json!({"handle": handle, "status": "running"})))
}

fn list_tool(hub: &ProcessHub, args: Value) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        handle_prefix: Option<String>,
    }

    let args: Args = parse_args(args)?;
    Ok(ok(hub.list_value(args.handle_prefix.as_deref())))
}

fn await_tool(
    hub: &ProcessHub,
    args: Value,
    cancelled: Option<&AtomicBool>,
) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        handle: String,
        timeout_ms: Option<i64>,
    }

    let args: Args = parse_args(args)?;
    let handle = validate_handle(&args.handle)?;
    let timeout_ms = match args.timeout_ms {
        Some(ms) if ms < 0 => return Err("timeout_ms must not be negative".into()),
        Some(ms) if ms > MAX_AWAIT_TIMEOUT_MS => {
            return Err(format!("timeout_ms must be at most {MAX_AWAIT_TIMEOUT_MS}"));
        }
        Some(ms) => ms,
        None => DEFAULT_AWAIT_TIMEOUT_MS,
    };
    let outcome =
        hub.await_process(&handle, Duration::from_millis(timeout_ms as u64), cancelled)?;
    let snapshot = outcome.snapshot;
    let mut value = json!({
        "handle": handle,
        "status": snapshot.status.label(),
        "timed_out": outcome.timed_out,
        "exit_code": snapshot.exit_code,
        "elapsed_ms": snapshot.elapsed_ms,
        "output": snapshot.output,
    });
    if let Some(full_output) = snapshot.full_output {
        value["full_output"] = json!(full_output.to_string_lossy());
    }
    if let Some(error) = snapshot.error {
        value["error"] = json!(error);
    }
    Ok(ok(value))
}

fn output_tool(hub: &ProcessHub, args: Value) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        handle: String,
    }

    let args: Args = parse_args(args)?;
    let handle = validate_handle(&args.handle)?;
    let snapshot = hub.read_output(&handle)?;
    let mut value = json!({
        "handle": handle,
        "status": snapshot.status.label(),
        "exit_code": snapshot.exit_code,
        "elapsed_ms": snapshot.elapsed_ms,
        "output": snapshot.output,
    });
    if let Some(full_output) = snapshot.full_output {
        value["full_output"] = json!(full_output.to_string_lossy());
    }
    if let Some(error) = snapshot.error {
        value["error"] = json!(error);
    }
    Ok(ok(value))
}

fn stop_tool(hub: &ProcessHub, args: Value) -> Result<ToolResult, String> {
    #[derive(Deserialize)]
    struct Args {
        handle: String,
    }

    let args: Args = parse_args(args)?;
    let handle = validate_handle(&args.handle)?;
    let outcome = hub.stop(&handle)?;
    let mut value = json!({
        "handle": handle,
        "previous_status": outcome.previous_status.label(),
        "status": outcome.snapshot.status.label(),
        "exit_code": outcome.snapshot.exit_code,
        "elapsed_ms": outcome.snapshot.elapsed_ms,
        "output": outcome.snapshot.output,
    });
    if let Some(full_output) = outcome.snapshot.full_output {
        value["full_output"] = json!(full_output.to_string_lossy());
    }
    Ok(ok(value))
}

fn ok(value: Value) -> ToolResult {
    ToolResult {
        output: value.to_string(),
        images: Vec::new(),
        is_error: false,
    }
}

fn failure(message: String) -> ToolResult {
    ToolResult {
        output: message,
        images: Vec::new(),
        is_error: true,
    }
}

fn limit_tail(text: &str, max_chars: usize) -> String {
    let chars = text.chars().count();
    if chars <= max_chars {
        return text.to_owned();
    }
    let skip = chars - max_chars;
    let mut output = text.chars().skip(skip).collect::<String>();
    output.insert_str(0, "... (truncated)\n");
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ToolCall;
    use crate::tools::execute_batch;

    fn environment<'a>(directory: &'a std::path::Path) -> ToolEnvironment<'a> {
        ToolEnvironment {
            cwd: directory,
            data_dir: directory,
            config_dir: directory,
            session_id: "test",
            session_file: None,
            model: "test",
            thinking_level: "off",
            conversation: &[],
        }
    }

    fn call_on(hub: &ProcessHub, directory: &std::path::Path, arguments: Value) -> ToolResult {
        execute(
            hub,
            BACKGROUND_TOOL,
            &arguments.to_string(),
            &environment(directory),
            None,
        )
    }

    fn value(result: &ToolResult) -> Value {
        assert!(!result.is_error, "{}", result.output);
        serde_json::from_str(&result.output).unwrap()
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "condition timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn cancelled_launch_does_not_register_a_process() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        let result = execute(
            &hub,
            BACKGROUND_TOOL,
            r#"{"action":"run","handle":"cancelled","command":"true"}"#,
            &environment(directory.path()),
            Some(&AtomicBool::new(true)),
        );
        assert!(result.is_error);
        assert!(hub.status_view().processes.is_empty());
    }

    #[test]
    fn schema_is_stable_and_tool_is_registered() {
        assert_eq!(SPEC.name, BACKGROUND_TOOL);
        assert_eq!(
            SPEC.parameters["properties"]["action"]["enum"],
            json!(ACTIONS)
        );
        assert_eq!(SPEC.parameters["required"], json!(["action"]));
        assert!(is_tool(BACKGROUND_TOOL));
        assert!(!is_tool("bash"));
    }

    #[test]
    fn run_await_reads_output_and_lists_running_processes() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        let started = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"greet","command":"printf 'hello\\nworld\\n'"}),
        ));
        assert_eq!(started["handle"], "greet");
        assert_eq!(started["status"], "running");
        let awaited = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"greet","timeout_ms":5000}),
        ));
        assert_eq!(awaited["status"], "exited");
        assert_eq!(awaited["exit_code"], 0);
        assert_eq!(awaited["timed_out"], false);
        assert_eq!(awaited["output"], "hello\nworld\n");

        let second = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"greet","timeout_ms":0}),
        ));
        assert_eq!(second["status"], "exited");
        assert_eq!(second["output"], "");

        let listed = value(&call_on(&hub, directory.path(), json!({"action":"list"})));
        assert_eq!(
            listed["processes"][0],
            json!({
                "handle":"greet",
                "status":"exited",
                "exit_code":0,
                "command":"printf 'hello\\nworld\\n'",
                "elapsed_ms": listed["processes"][0]["elapsed_ms"],
                "pid": listed["processes"][0]["pid"],
            })
        );
    }

    #[test]
    fn configured_process_limit_caps_running_processes() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        let hub = ProcessHub::with_max_processes(2);
        for handle in ["one", "two"] {
            value(&call_on(
                &hub,
                cwd,
                json!({"action":"run","handle":handle,"command":"sleep 30"}),
            ));
        }
        let error = call_on(
            &hub,
            cwd,
            json!({"action":"run","handle":"three","command":"sleep 30"}),
        );
        assert!(
            error.is_error
                && error
                    .output
                    .contains("No free background process slots (2 processes are already running)"),
            "{}",
            error.output
        );
        assert_eq!(hub.status_view().max, 2);
        value(&call_on(&hub, cwd, json!({"action":"stop","handle":"one"})));
        value(&call_on(&hub, cwd, json!({"action":"stop","handle":"two"})));
    }

    #[test]
    fn eviction_preserves_notices_and_failed_launch_preserves_history() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        let hub = ProcessHub::with_max_processes(1);
        let run = |handle: &str, command: &str| {
            call_on(
                &hub,
                cwd,
                json!({"action":"run", "handle":handle, "command":command}),
            )
        };
        value(&run("first", "printf first"));
        wait_until(|| hub.running_count() == 0);
        // An embedded NUL makes spawning fail before the shell starts.
        assert!(run("broken", "printf \0").is_error);
        assert_eq!(hub.read_output("first").unwrap().output, "first");
        value(&run("second", "printf second"));
        wait_until(|| hub.running_count() == 0);
        assert!(hub.read_output("first").is_err());
        let notices = hub.take_notices();
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].body, "first");
        assert_eq!(notices[1].body, "second");
        assert!(hub.take_notices().is_empty());
    }

    #[test]
    fn lowering_process_limit_blocks_new_runs_and_reruns_until_capacity_returns() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        let hub = ProcessHub::with_max_processes(2);
        value(&call_on(
            &hub,
            cwd,
            json!({"action":"run","handle":"done","command":"true"}),
        ));
        wait_until(|| hub.running_count() == 0);
        value(&call_on(
            &hub,
            cwd,
            json!({"action":"run","handle":"busy","command":"sleep 30"}),
        ));
        hub.set_max_processes(1);
        let rerun = json!({"action":"rerun","handle":"done"});
        let new_run = json!({"action":"run","handle":"other","command":"true"});
        assert!(call_on(&hub, cwd, rerun.clone()).is_error);
        assert!(call_on(&hub, cwd, new_run).is_error);
        value(&call_on(
            &hub,
            cwd,
            json!({"action":"stop","handle":"busy"}),
        ));
        value(&call_on(&hub, cwd, rerun));
        wait_until(|| hub.running_count() == 0);
        assert_eq!(hub.status_view().processes.len(), 1);
    }

    #[test]
    fn rerun_reuses_the_saved_command_owner_and_timeout_with_fresh_output() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        let hub = ProcessHub::new();
        let command =
            "if test -e marker; then printf second; else touch marker; printf first; exit 7; fi";
        let run = json!({"action":"run","handle":"check","command": command,"timeout":10});
        value(&execute_with_owner(
            &hub,
            "worker",
            BACKGROUND_TOOL,
            &run.to_string(),
            &environment(cwd),
            None,
        ));
        wait_until(|| hub.running_count() == 0);

        // Do not read the first run's output or poll notices before rerunning.
        // Providers sometimes populate every field regardless of the action.
        let rerun = json!({"action":"rerun","handle":"check","command":"printf wrong","timeout":0});
        assert_eq!(
            value(&call_on(&hub, cwd, rerun)),
            json!({"handle":"check","status":"running"})
        );
        let result = value(&call_on(
            &hub,
            cwd,
            json!({"action":"await","handle":"check","timeout_ms":5000}),
        ));
        assert_eq!(result["exit_code"], 0);
        assert_eq!(result["output"], "second");
        let view = hub.status_view();
        assert_eq!(view.processes.len(), 1);
        assert_eq!(view.processes[0].owner, "worker");
        assert_eq!(view.processes[0].timeout, Some(Duration::from_secs(10)));
        let notices = hub.take_notices();
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].params, "check exited 7");
        assert_eq!(notices[1].params, "check exited");
        assert!(hub.take_notices().is_empty());
    }

    #[test]
    fn rerun_requires_a_known_finished_handle_and_can_restart_a_stopped_job() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        let hub = ProcessHub::new();
        let call = |action| call_on(&hub, cwd, json!({"action":action,"handle":"job"}));
        let missing = call("rerun");
        assert!(missing.is_error && missing.output.contains("not found"));
        value(&call_on(
            &hub,
            cwd,
            json!({"action":"run","handle":"job","command":"sleep 30"}),
        ));
        let running = call("rerun");
        assert!(running.is_error && running.output.contains("still running"));
        assert_eq!(hub.running_count(), 1);
        assert_eq!(value(&call("stop"))["status"], "stopped");
        assert_eq!(value(&call("rerun"))["status"], "running");
        assert_eq!(value(&call("stop"))["status"], "stopped");
    }

    #[test]
    fn await_timeout_returns_partial_output_and_output_reads_without_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"speak","command":"printf first; sleep 5"}),
        ));
        let waited = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"speak","timeout_ms":150}),
        ));
        assert_eq!(waited["status"], "running");
        assert_eq!(waited["timed_out"], true);
        assert_eq!(waited["output"], "first");

        let read = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"output","handle":"speak"}),
        ));
        assert_eq!(read["status"], "running");
        assert_eq!(read["output"], "");

        let stopped = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"stop","handle":"speak"}),
        ));
        assert_eq!(stopped["previous_status"], "running");
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(hub.running_count(), 0);
    }

    #[test]
    fn stop_terminates_process_group_and_duplicate_handles_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        let _ = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"sleeper","command":"sleep 30"}),
        ));
        wait_until(|| hub.running_count() == 1);
        let duplicate = call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"sleeper","command":"true"}),
        );
        assert!(duplicate.is_error);
        assert!(duplicate.output.contains("already exists"));

        let stopped = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"stop","handle":"sleeper"}),
        ));
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(hub.running_count(), 0);
        let listed = value(&call_on(&hub, directory.path(), json!({"action":"list"})));
        assert_eq!(listed["processes"][0]["status"], "stopped");
    }

    #[test]
    fn run_timeout_kills_the_process_and_nonzero_exit_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"slow","command":"sleep 30","timeout":0.1}),
        ));
        let awaited = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"slow","timeout_ms":5000}),
        ));
        assert_eq!(awaited["status"], "timed_out");
        assert!(awaited["error"].as_str().unwrap().contains("timed out"));

        value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"fail","command":"printf bad; exit 3"}),
        ));
        let failed = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"fail","timeout_ms":5000}),
        ));
        assert_eq!(failed["status"], "exited");
        assert_eq!(failed["exit_code"], 3);
        assert!(failed["output"].as_str().unwrap().starts_with("bad"));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_applies_to_writing_descendants_after_shell_exit() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        value(&call_on(
            &hub,
            directory.path(),
            json!({
                "action": "run", "handle": "child", "timeout": 0.2,
                "command": "(for i in {1..100}; do echo tick; sleep 0.02; done) & exit 0"
            }),
        ));
        let result = value(&call_on(
            &hub,
            directory.path(),
            json!({
                "action": "await", "handle": "child", "timeout_ms": 5000
            }),
        ));
        assert_eq!(result["status"], "timed_out");
        assert_eq!(result["exit_code"], 0);
    }

    #[test]
    fn provider_can_send_all_declared_fields_for_each_action() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        let mut args = json!({
            "action": "run", "handle": "checks", "command": "printf done",
            "timeout": 600, "timeout_ms": 1000, "handle_prefix": ""
        });
        let call = |args: &Value| value(&call_on(&hub, directory.path(), args.clone()));
        assert_eq!(call(&args)["status"], "running");
        args["action"] = json!("await");
        args["timeout_ms"] = json!(5000);
        assert_eq!(call(&args)["output"], "done");
        args["action"] = json!("list");
        args["handle_prefix"] = json!("other");
        assert_eq!(call(&args)["processes"], json!([]));
        args["action"] = json!("output");
        assert_eq!(call(&args)["output"], "");
        args["action"] = json!("stop");
        assert_eq!(call(&args)["previous_status"], "exited");
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        for arguments in [
            json!({}),
            json!({"action":"missing"}),
            json!({"action":"rerun"}),
            json!({"action":"rerun","handle":"Bad Name"}),
            json!({"action":"run","handle":"Bad Name","command":"true"}),
            json!({"action":"run","handle":"ok","command":""}),
            json!({"action":"run","handle":"ok","command":"true","timeout":0}),
            json!({"action":"run","handle":"ok","command":"true","extra":1}),
            json!({"action":"await","handle":"ok","timeout_ms":-1}),
            json!({"action":"await","handle":"ok","timeout_ms":MAX_AWAIT_TIMEOUT_MS + 1}),
            json!({"action":"list","extra":1}),
        ] {
            let result = call_on(&hub, directory.path(), arguments);
            assert!(result.is_error, "{} should fail", result.output);
        }
        assert!(
            call_on(
                &hub,
                directory.path(),
                json!({"action":"stop","handle":"missing"})
            )
            .is_error
        );
    }

    #[test]
    fn shutdown_kills_running_processes_and_clears_status() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"daemon","command":"sleep 30"}),
        ));
        wait_until(|| hub.running_count() == 1);
        assert!(
            hub.status_view()
                .processes
                .iter()
                .any(|process| process.handle == "daemon")
        );
        hub.shutdown();
        assert_eq!(hub.running_count(), 0);
        assert!(hub.status_view().processes.is_empty());
        let listed = value(&call_on(&hub, directory.path(), json!({"action":"list"})));
        assert_eq!(listed["processes"], json!([]));
        // The closed hub rejects new work.
        assert!(
            call_on(
                &hub,
                directory.path(),
                json!({"action":"run","handle":"x","command":"true"})
            )
            .is_error
        );
    }

    #[test]
    fn finished_processes_produce_one_notice_with_output() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"done","command":"printf result"}),
        ));
        let awaited = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"done","timeout_ms":5000}),
        ));
        assert_eq!(awaited["output"], "result");
        let notices = hub.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].params, "done exited");
        assert_eq!(notices[0].body, "result");
        assert!(hub.take_notices().is_empty());
    }

    #[test]
    fn large_output_is_bounded_and_saved_to_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"big","command":"seq 1 30000"}),
        ));
        let awaited = value(&call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"big","timeout_ms":5000}),
        ));
        let output = awaited["output"].as_str().unwrap();
        assert!(output.len() <= MAX_PENDING_BYTES + 100, "{}", output.len());
        assert!(output.contains("earlier bytes omitted"));
        let full = awaited["full_output"].as_str().expect("full output path");
        let saved = std::fs::read_to_string(full).unwrap();
        assert!(saved.starts_with("1\n2\n"));
        assert!(saved.ends_with("29999\n30000\n"));
    }

    #[test]
    fn app_mode_and_ps_command_track_running_processes() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::App::new("root".into());
        app.install_session(crate::session::SessionManager::in_memory(directory.path()));
        let hub = app.subagents.processes();
        let started = call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"server","command":"sleep 30"}),
        );
        assert!(!started.is_error, "{}", started.output);
        wait_until(|| hub.running_count() == 1);
        app.poll_processes();
        assert!(
            app.status.active_modes.contains(&"1ps".to_owned()),
            "{:?}",
            app.status.active_modes
        );

        crate::commands::find("ps")
            .unwrap()
            .execute(&mut app, "/ps");
        assert!(app.chat.iter().any(|item| matches!(
            item,
            crate::chat::ChatItem::System { name, params, body, .. }
                if name == "process list"
                    && params == "$0 &1 >0"
                    && body
                        .lines()
                        .any(|line| line.starts_with("&server running "))
        )));

        let stopped = call_on(
            &hub,
            directory.path(),
            json!({"action":"stop","handle":"server"}),
        );
        assert!(!stopped.is_error, "{}", stopped.output);
        wait_until(|| hub.running_count() == 0);
        app.poll_processes();
        assert!(
            !app.status
                .active_modes
                .iter()
                .any(|mode| mode.ends_with("ps")),
            "{:?}",
            app.status.active_modes
        );
    }

    #[test]
    fn app_poll_processes_emits_background_notice() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = crate::app::App::new("root".into());
        app.install_session(crate::session::SessionManager::in_memory(directory.path()));
        let hub = app.subagents.processes();
        let started = call_on(
            &hub,
            directory.path(),
            json!({"action":"run","handle":"job","command":"printf ready"}),
        );
        assert!(!started.is_error, "{}", started.output);
        let awaited = call_on(
            &hub,
            directory.path(),
            json!({"action":"await","handle":"job","timeout_ms":5000}),
        );
        assert!(!awaited.is_error, "{}", awaited.output);
        app.poll_processes();
        assert!(app.chat.iter().any(|item| matches!(
            item,
            crate::chat::ChatItem::ToolCall { id, name, arguments, result, .. }
                if id.is_empty()
                    && name == crate::processes::BACKGROUND_TOOL
                    && arguments == "job exited"
                    && result == "ready"
        )));
        let count = app.chat.len();
        app.poll_processes();
        assert_eq!(app.chat.len(), count, "notice is emitted only once");
    }

    #[test]
    fn ctrl_b_with_no_free_slots_keeps_the_command_in_the_foreground() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::with_max_processes(0);
        let token = hub.register_detach();
        assert!(hub.request_detach());
        let result = crate::tools::bash::execute_detachable(
            &ToolCall {
                id: "foreground".into(),
                name: "bash".into(),
                arguments: json!({"command":"sleep 0.05; printf finished"}).to_string(),
            },
            &environment(directory.path()),
            None,
            None,
            crate::tools::bash::BashDetach {
                hub: &hub,
                owner: "root",
                token: &token,
            },
        );
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(result.output, "finished");
        assert!(hub.status_view().processes.is_empty());
        assert!(!token.requested());
        hub.set_max_processes(1);
        assert!(hub.request_detach());
        assert!(hub.detach_slot(&token).is_some());
    }

    #[test]
    fn ctrl_b_detaches_a_running_bash_tool_into_a_background_process() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        let mut tools = crate::tools::RunTools::with_processes(
            directory.path(),
            directory.path(),
            directory.path(),
            hub.clone(),
        );
        let environment = environment(directory.path());
        let calls = vec![ToolCall {
            id: "call_1".into(),
            name: "bash".into(),
            arguments: json!({"command":"sleep 5"}).to_string(),
        }];
        let cancelled = AtomicBool::new(false);
        let results = std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                execute_batch(
                    &mut tools,
                    &calls,
                    &environment,
                    &cancelled,
                    &|_| {},
                    &|_, _| {},
                    &mut |_, _, _| {},
                )
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !hub.request_detach() {
                assert!(Instant::now() < deadline, "bash tool never registered");
                std::thread::sleep(Duration::from_millis(5));
            }
            handle.join().unwrap()
        });
        assert!(!results[0].0.is_error, "{}", results[0].0.output);
        assert!(
            results[0]
                .0
                .output
                .contains("Command moved to background as `bash_1`"),
            "{}",
            results[0].0.output
        );
        assert_eq!(hub.running_count(), 1);
        let view = hub.status_view();
        assert_eq!(view.processes[0].handle, "bash_1");
        assert_eq!(view.processes[0].owner, "root");

        let stopped = execute_with_owner(
            &hub,
            "root",
            BACKGROUND_TOOL,
            &json!({"action":"stop","handle":"bash_1"}).to_string(),
            &environment,
            None,
        );
        assert!(!stopped.is_error, "{}", stopped.output);
        assert_eq!(hub.running_count(), 0);
    }

    #[test]
    fn parallel_safe_actions_are_not_required_and_batch_dispatch_works() {
        let directory = tempfile::tempdir().unwrap();
        let hub = ProcessHub::new();
        let mut tools = crate::tools::RunTools::with_processes(
            directory.path(),
            directory.path(),
            directory.path(),
            hub.clone(),
        );
        let environment = environment(directory.path());
        let calls = vec![
            ToolCall {
                id: "call_1".into(),
                name: BACKGROUND_TOOL.into(),
                arguments: json!({"action":"run","handle":"batch","command":"printf batched"})
                    .to_string(),
            },
            ToolCall {
                id: "call_2".into(),
                name: BACKGROUND_TOOL.into(),
                arguments: json!({"action":"await","handle":"batch","timeout_ms":5000}).to_string(),
            },
        ];
        let cancelled = AtomicBool::new(false);
        let results = execute_batch(
            &mut tools,
            &calls,
            &environment,
            &cancelled,
            &|_| {},
            &|_, _| {},
            &mut |_, _, _| {},
        );
        assert_eq!(results.len(), 2);
        assert!(!results[0].0.is_error, "{}", results[0].0.output);
        let awaited: Value = serde_json::from_str(&results[1].0.output).unwrap();
        assert_eq!(awaited["output"], "batched");
    }
}
