//! One PTY-backed terminal. The pane outlives clients: its reader and waiter
//! threads are owned by the session, not by any attached TUI client.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, anyhow};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use parking_lot::Mutex;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc;
use vt100::{Callbacks, Parser, Screen};

use crate::config::PaneConfig;
use crate::session::{PaneId, SessionEvent};
use crate::theme::{self, Appearance, Palette};

pub const MIN_ROWS: u16 = 1;
pub const MIN_COLS: u16 = 1;
pub const MAX_ROWS: u16 = 500;
pub const MAX_COLS: u16 = 1000;

const RESTART_DELAY: Duration = Duration::from_millis(350);

/// Everything needed to start a pane.
#[derive(Debug, Clone)]
pub struct PaneSpec {
    pub config: PaneConfig,
    pub env: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub appearance: Appearance,
    pub shell: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneStatus {
    Running,
    Exited {
        code: Option<u32>,
        signal: Option<String>,
    },
}

impl PaneStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, PaneStatus::Running)
    }
}

pub struct Pane {
    id: PaneId,
    spec: PaneSpec,
    state: Mutex<PaneState>,
    process: Mutex<Option<Process>>,
    next_generation: AtomicU64,
    closed: AtomicBool,
    reopen: AtomicBool,
    events: mpsc::UnboundedSender<SessionEvent>,
}

struct PaneState {
    parser: Parser<PaneCallbacks>,
    status: PaneStatus,
}

/// Answers the handful of terminal queries that interactive programs use to
/// discover capabilities. vt100 consumes these sequences without replying, so
/// replies are collected in callbacks and written back after each chunk.
#[derive(Debug)]
struct PaneCallbacks {
    responses: String,
    palette: Palette,
}

impl Default for PaneCallbacks {
    fn default() -> Self {
        Self::new(Appearance::default())
    }
}

impl PaneCallbacks {
    fn new(appearance: Appearance) -> Self {
        Self {
            responses: String::new(),
            palette: theme::palette(appearance),
        }
    }

    fn osc_color(&mut self, code: &str, color: theme::Rgb) {
        use std::fmt::Write as _;
        let _ = write!(self.responses, "\x1b]{code};rgb:{}\x1b\\", color.xterm());
    }

    fn take_responses(&mut self) -> String {
        std::mem::take(&mut self.responses)
    }

    fn cursor_report(&mut self, screen: &Screen, private: bool) {
        use std::fmt::Write as _;
        let (row, col) = screen.cursor_position();
        if private {
            let _ = write!(&mut self.responses, "\x1b[?{};{};1R", row + 1, col + 1);
        } else {
            let _ = write!(&mut self.responses, "\x1b[{};{}R", row + 1, col + 1);
        }
    }
}

impl Callbacks for PaneCallbacks {
    fn unhandled_osc(&mut self, _screen: &mut Screen, params: &[&[u8]]) {
        let Some(kind) = params.first().copied() else {
            return;
        };
        let second = params.get(1).copied();
        match (kind, second) {
            (b"10", Some(b"?")) => self.osc_color("10", self.palette.foreground),
            (b"11", Some(b"?")) => self.osc_color("11", self.palette.background),
            (b"12", Some(b"?")) => self.osc_color("12", self.palette.cursor),
            (b"4", Some(index)) if params.get(2).is_some_and(|query| *query == b"?") => {
                let Some(index) = std::str::from_utf8(index)
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
                else {
                    return;
                };
                if let Some(color) = self.palette.ansi.get(index) {
                    use std::fmt::Write as _;
                    let _ = write!(
                        &mut self.responses,
                        "\x1b]4;{index};rgb:{}\x1b\\",
                        color.xterm()
                    );
                }
            }
            _ => {}
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        use std::fmt::Write as _;
        let first = params.first().and_then(|param| param.first()).copied();
        match (i1, c) {
            (None, 'n') => match first {
                Some(5) => self.responses.push_str("\x1b[0n"),
                Some(6) => self.cursor_report(screen, false),
                _ => {}
            },
            (Some(b'?'), 'n') if first == Some(6) => self.cursor_report(screen, true),
            (None, 'c') if first.is_none() || first == Some(0) => {
                self.responses.push_str("\x1b[?64;1;2;6;9;15;18;21;22c")
            }
            (Some(b'>'), 'c') if first.is_none() || first == Some(0) => {
                self.responses.push_str("\x1b[>41;370;0c");
            }
            (None, 't') if first == Some(18) || first == Some(19) => {
                let (rows, cols) = screen.size();
                let code = if first == Some(18) { 8 } else { 9 };
                let _ = write!(
                    &mut self.responses,
                    "\x1b[{code};{};{}t",
                    rows.get(),
                    cols.get()
                );
            }
            _ => {}
        }
    }
}

struct Process {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    pgid: Option<i32>,
    generation: u64,
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.signal(Signal::SIGKILL);
    }
}

impl Pane {
    pub fn spawn(
        id: PaneId,
        mut spec: PaneSpec,
        size: (u16, u16),
        events: mpsc::UnboundedSender<SessionEvent>,
    ) -> Arc<Self> {
        if spec.config.command.is_empty() {
            spec.config.command =
                resolve_command(&[], &spec.shell).unwrap_or_else(|_| vec!["/bin/sh".into()]);
        }
        let (rows, cols) = sanitize_size(size.0, size.1);
        let parser = Parser::new_with_callbacks(rows, cols, 0, PaneCallbacks::new(spec.appearance));
        let started = Self::start_process(&spec, rows.get(), cols.get());
        let pane = Arc::new(Self {
            id,
            spec,
            state: Mutex::new(PaneState {
                parser,
                status: PaneStatus::Running,
            }),
            process: Mutex::new(None),
            next_generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            reopen: AtomicBool::new(true),
            events,
        });

        match started {
            Ok((mut process, reader)) => {
                let generation = pane.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
                process.generation = generation;
                *pane.process.lock() = Some(process);
                pane.spawn_reader(reader, generation);
            }
            Err(err) => {
                tracing::warn!(
                    pane = id.get(),
                    command = ?pane.config().command,
                    error = %err,
                    "failed to start pane"
                );
                pane.fail(&err);
            }
        }
        pane.spawn_waiter();
        pane
    }

    pub fn id(&self) -> PaneId {
        self.id
    }

    pub fn config(&self) -> &PaneConfig {
        &self.spec.config
    }

    pub fn display_command(&self) -> String {
        self.spec.config.command.join(" ")
    }

    pub fn status(&self) -> PaneStatus {
        self.state.lock().status.clone()
    }

    pub fn is_running(&self) -> bool {
        self.status().is_running()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn size(&self) -> (u16, u16) {
        let state = self.state.lock();
        let (rows, cols) = state.parser.screen().size();
        (rows.get(), cols.get())
    }

    /// Runs `f` with the visible terminal screen. The callback runs under the
    /// pane lock, so it must not block.
    pub fn with_screen<T>(&self, f: impl FnOnce(&Screen) -> T) -> T {
        let state = self.state.lock();
        f(state.parser.screen())
    }

    /// Plain-text contents, useful for diagnostics and tests.
    pub fn contents(&self) -> String {
        self.with_screen(|screen| screen.contents())
    }

    pub fn write_input(&self, bytes: &[u8]) -> io::Result<()> {
        self.write_input_inner(None, bytes)
    }

    fn write_input_for_generation(&self, generation: u64, bytes: &[u8]) -> io::Result<()> {
        self.write_input_inner(Some(generation), bytes)
    }

    fn write_input_inner(&self, generation: Option<u64>, bytes: &[u8]) -> io::Result<()> {
        let mut process = self.process.lock();
        let Some(process) = process.as_mut() else {
            return Ok(());
        };
        if generation.is_some_and(|expected| process.generation != expected) {
            return Ok(());
        }
        process.writer.write_all(bytes)?;
        process.writer.flush()
    }

    /// Applies a new pane size. Sizes are owned by the daemon layout.
    pub fn resize(&self, rows: u16, cols: u16) {
        let (rows, cols) = sanitize_size(rows, cols);
        {
            let mut state = self.state.lock();
            let (current_rows, current_cols) = state.parser.screen().size();
            if current_rows == rows && current_cols == cols {
                return;
            }
            state.parser.set_size(rows, cols);
        }
        if let Some(process) = self.process.lock().as_ref() {
            let result = process.master.resize(PtySize {
                rows: rows.get(),
                cols: cols.get(),
                pixel_width: 0,
                pixel_height: 0,
            });
            if let Err(err) = result {
                tracing::warn!(pane = self.id.get(), error = %err, "could not resize PTY");
            }
        }
    }

    /// Politely stops the pane's process group, escalating to SIGKILL.
    pub fn terminate(self: &Arc<Self>) {
        self.closed.store(true, Ordering::Release);
        self.signal(Signal::SIGTERM);
        let pane = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name(format!("mmux-reaper-{}", self.id.get()))
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(2));
                if pane.is_running() {
                    pane.signal(Signal::SIGKILL);
                }
            });
        if let Err(err) = spawned {
            tracing::error!(pane = self.id.get(), error = %err, "could not start pane reaper");
        }
    }

    pub fn kill(&self) {
        self.closed.store(true, Ordering::Release);
        self.signal(Signal::SIGKILL);
    }

    fn signal(&self, signal: Signal) {
        let process = self.process.lock();
        if let Some(process) = process.as_ref() {
            Self::signal_process(self.id, process, signal);
        }
    }

    fn signal_process(id: PaneId, process: &Process, signal: Signal) {
        if let Some(pgid) = process.pgid.filter(|pgid| *pgid > 1) {
            if let Err(err) = killpg(Pid::from_raw(pgid), signal) {
                tracing::debug!(pane = id.get(), %pgid, %signal, error = %err, "killpg failed");
            }
        } else if let Some(pid) = process
            .child
            .process_id()
            .and_then(|pid| i32::try_from(pid).ok())
        {
            let _ = kill(Pid::from_raw(pid), signal);
        }
    }

    fn restart_process(self: &Arc<Self>) {
        if self.is_closed() {
            return;
        }
        let (rows, cols) = self.size();
        match Self::start_process(&self.spec, rows, cols) {
            Ok((mut process, reader)) => {
                let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
                process.generation = generation;
                let mut current = self.process.lock();
                let (rows, cols) = self.size();
                if let Err(err) = process.master.resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                }) {
                    tracing::warn!(
                        pane = self.id.get(),
                        error = %err,
                        "could not resize restarted PTY"
                    );
                }
                *current = Some(process);
                drop(current);
                self.state.lock().status = PaneStatus::Running;
                if self.is_closed() {
                    self.signal(Signal::SIGKILL);
                    return;
                }
                tracing::info!(
                    pane = self.id.get(),
                    command = ?self.config().command,
                    "restarted pane command"
                );
                self.spawn_reader(reader, generation);
                let _ = self.events.send(SessionEvent::PaneStatus { pane: self.id });
            }
            Err(err) => {
                tracing::warn!(
                    pane = self.id.get(),
                    command = ?self.config().command,
                    error = %err,
                    "failed to restart pane"
                );
                self.fail(&err);
            }
        }
    }

    fn start_process(
        spec: &PaneSpec,
        rows: u16,
        cols: u16,
    ) -> anyhow::Result<(Process, Box<dyn Read + Send>)> {
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("could not open a PTY")?;

        let (program, args) = spec
            .config
            .command
            .split_first()
            .expect("pane command is resolved");

        let mut command = CommandBuilder::new(program);
        for arg in args {
            command.arg(arg);
        }
        command.cwd(&spec.cwd);
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        command.env("TERM_PROGRAM", "mmux");
        command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));

        let reader = pair
            .master
            .try_clone_reader()
            .context("could not read from PTY")?;
        let writer = pair
            .master
            .take_writer()
            .context("could not write to PTY")?;
        let child = pair
            .slave
            .spawn_command(command)
            .with_context(|| format!("could not start `{program}`"))?;
        drop(pair.slave);
        let pgid = pair
            .master
            .process_group_leader()
            .or_else(|| child.process_id().and_then(|pid| i32::try_from(pid).ok()));

        Ok((
            Process {
                master: pair.master,
                writer,
                child,
                pgid,
                generation: 0,
            },
            reader,
        ))
    }

    fn spawn_reader(self: &Arc<Self>, mut reader: Box<dyn Read + Send>, generation: u64) {
        let pane = Arc::clone(self);
        let name = format!("mmux-reader-{}-{generation}", self.id.get());
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        let responses = {
                            let mut state = pane.state.lock();
                            state.parser.process(&buffer[..count]);
                            state.parser.callbacks_mut().take_responses()
                        };
                        let _ = pane.events.send(SessionEvent::PaneOutput { pane: pane.id });
                        if !responses.is_empty()
                            && let Err(err) =
                                pane.write_input_for_generation(generation, responses.as_bytes())
                        {
                            tracing::debug!(
                                pane = pane.id.get(),
                                error = %err,
                                "could not answer terminal query"
                            );
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        if let Err(err) = spawned {
            tracing::error!(pane = self.id.get(), error = %err, "could not start pane reader");
        }
    }

    fn spawn_waiter(self: &Arc<Self>) {
        let pane = Arc::clone(self);
        let name = format!("mmux-waiter-{}", self.id.get());
        let spawned = std::thread::Builder::new().name(name).spawn(move || loop {
            let status = {
                let mut process = pane.process.lock();
                match process.as_mut() {
                    Some(process) => process.child.try_wait(),
                    None => {
                        drop(process);
                        // A natural exit reopens the pane; `closed` is set by
                        // an intentional close and `reopen` is cleared when the
                        // program cannot be started at all.
                        if pane.is_closed() || !pane.reopen.load(Ordering::Acquire) {
                            return;
                        }
                        std::thread::sleep(RESTART_DELAY);
                        if !pane.is_closed() && pane.reopen.load(Ordering::Acquire) {
                            pane.restart_process();
                        }
                        continue;
                    }
                }
            };
            match status {
                Ok(Some(status)) => {
                    let signal = status.signal().map(str::to_owned);
                    let code = signal.is_none().then(|| status.exit_code());
                    pane.finish(code, signal);
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(err) => {
                    tracing::warn!(pane = pane.id.get(), error = %err, "could not wait for pane");
                    std::thread::sleep(RESTART_DELAY);
                }
            }
        });
        if let Err(err) = spawned {
            tracing::error!(pane = self.id.get(), error = %err, "could not start pane waiter");
        }
    }

    fn fail(&self, err: &anyhow::Error) {
        self.reopen.store(false, Ordering::Release);
        let message = format!(
            "\r\nmmux: could not start `{}`\r\n{}: {err}\r\n",
            self.display_command(),
            self.spec.cwd.display()
        );
        {
            let mut state = self.state.lock();
            state.parser.process(message.as_bytes());
            state.status = PaneStatus::Exited {
                code: None,
                signal: None,
            };
        }
        let _ = self.events.send(SessionEvent::PaneStatus { pane: self.id });
    }

    fn finish(&self, code: Option<u32>, signal: Option<String>) {
        {
            let mut state = self.state.lock();
            if !state.status.is_running() {
                return;
            }
            state.status = PaneStatus::Exited { code, signal };
        }
        let _ = self.process.lock().take();
        let _ = self.events.send(SessionEvent::PaneStatus { pane: self.id });
    }
}

fn clamp_cols(cols: u16) -> u16 {
    cols.clamp(MIN_COLS, MAX_COLS)
}

fn clamp_rows(rows: u16) -> u16 {
    rows.clamp(MIN_ROWS, MAX_ROWS)
}

fn sanitize_size(rows: u16, cols: u16) -> (std::num::NonZeroU16, std::num::NonZeroU16) {
    let rows = std::num::NonZeroU16::new(clamp_rows(rows)).unwrap_or(std::num::NonZeroU16::MIN);
    let cols = std::num::NonZeroU16::new(clamp_cols(cols)).unwrap_or(std::num::NonZeroU16::MIN);
    (rows, cols)
}

/// Resolves an empty command to the configured shell.
pub fn resolve_command(command: &[String], shell: &str) -> anyhow::Result<Vec<String>> {
    if !command.is_empty() {
        return Ok(command.to_vec());
    }
    let shell = shell.trim();
    if shell.is_empty() {
        return Err(anyhow!("the default shell is empty"));
    }
    if shell.contains('\0') {
        return Err(anyhow!("the default shell contains a NUL byte"));
    }
    Ok(vec![shell.to_owned()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PaneConfig;
    use std::time::{Duration, Instant};

    fn spec(command: Vec<&str>, cwd: &std::path::Path) -> PaneSpec {
        PaneSpec {
            config: PaneConfig {
                command: command.into_iter().map(str::to_owned).collect(),
                env: BTreeMap::new(),
                ..Default::default()
            },
            env: BTreeMap::new(),
            cwd: cwd.to_path_buf(),
            appearance: Appearance::Dark,
            shell: crate::config::DEFAULT_SHELL.into(),
        }
    }

    fn test_pane(command: Vec<&str>, cwd: &std::path::Path) -> Arc<Pane> {
        let (events, _) = mpsc::unbounded_channel();
        Pane::spawn(PaneId::new(1), spec(command, cwd), (24, 80), events)
    }

    fn marker_pane(dir: &std::path::Path, marker: &std::path::Path) -> Arc<Pane> {
        let (events, _) = mpsc::unbounded_channel();
        let mut env = BTreeMap::new();
        env.insert("MARKER".into(), marker.to_string_lossy().into_owned());
        Pane::spawn(
            PaneId::new(1),
            PaneSpec {
                config: PaneConfig {
                    command: vec![
                        "sh".into(),
                        "-c".into(),
                        "echo start >> \"$MARKER\"; exec bash".into(),
                    ],
                    ..Default::default()
                },
                env,
                cwd: dir.to_path_buf(),
                appearance: Appearance::Dark,
                shell: crate::config::DEFAULT_SHELL.into(),
            },
            (24, 80),
            events,
        )
    }

    fn starts(marker: &std::path::Path) -> usize {
        std::fs::read_to_string(marker)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        predicate()
    }

    fn cwd() -> tempfile::TempDir {
        tempfile::TempDir::new().unwrap()
    }

    #[test]
    fn runs_in_the_requested_directory() {
        let dir = cwd();
        let pane = test_pane(vec!["sh", "-c", "pwd; sleep 5"], dir.path());
        assert!(
            wait_for(
                || pane
                    .contents()
                    .contains(&dir.path().to_string_lossy().to_string()),
                Duration::from_secs(5)
            ),
            "contents: {:?}",
            pane.contents()
        );
        pane.kill();
    }

    #[test]
    fn accepts_input() {
        let dir = cwd();
        let pane = test_pane(vec!["sh"], dir.path());
        assert!(wait_for(
            || !pane.contents().trim().is_empty(),
            Duration::from_secs(5)
        ));
        pane.write_input(b"printf 'MARKER-123\\n'\n").unwrap();
        assert!(
            wait_for(
                || pane.contents().contains("MARKER-123"),
                Duration::from_secs(5)
            ),
            "contents: {:?}",
            pane.contents()
        );
        pane.kill();
    }

    #[test]
    fn reports_exit_status() {
        let dir = cwd();
        let pane = test_pane(vec!["sh", "-c", "exit 7"], dir.path());
        assert!(
            wait_for(
                || matches!(pane.status(), PaneStatus::Exited { code: Some(7), .. }),
                Duration::from_secs(5)
            ),
            "status: {:?}",
            pane.status()
        );
        pane.kill();
    }

    #[test]
    fn restarts_the_same_command_after_it_exits() {
        let dir = cwd();
        let marker = dir.path().join("started");
        let pane = test_pane(
            vec![
                "sh",
                "-c",
                "if [ -e \"$1\" ]; then printf 'RESTARTED\\n'; sleep 60; fi; touch \"$1\"; exit 0",
                "mmux-test",
                marker.to_str().unwrap(),
            ],
            dir.path(),
        );
        assert!(
            wait_for(
                || pane.contents().contains("RESTARTED"),
                Duration::from_secs(5)
            ),
            "contents: {:?}",
            pane.contents()
        );
        assert!(pane.is_running());
        pane.kill();
    }

    #[test]
    fn reopens_a_shell_after_it_exits() {
        let dir = cwd();
        let marker = dir.path().join("starts");
        let pane = marker_pane(dir.path(), &marker);
        assert!(wait_for(|| starts(&marker) == 1, Duration::from_secs(5)));
        pane.write_input(b"exit\n").unwrap();
        assert!(
            wait_for(|| starts(&marker) >= 2, Duration::from_secs(5)),
            "starts: {}",
            starts(&marker)
        );
        pane.kill();
    }

    #[test]
    fn an_intentional_close_does_not_reopen() {
        let dir = cwd();
        let marker = dir.path().join("starts");
        let pane = marker_pane(dir.path(), &marker);
        assert!(wait_for(|| starts(&marker) == 1, Duration::from_secs(5)));
        pane.terminate();
        assert!(wait_for(|| !pane.is_running(), Duration::from_secs(5)));
        std::thread::sleep(RESTART_DELAY + Duration::from_millis(200));
        assert_eq!(starts(&marker), 1);
        pane.kill();
    }

    #[test]
    fn missing_program_is_reported_in_the_pane() {
        let dir = cwd();
        let pane = test_pane(vec!["definitely-not-a-real-program-mmux"], dir.path());
        assert!(wait_for(
            || pane.contents().contains("could not start"),
            Duration::from_secs(5)
        ));
        assert!(matches!(
            pane.status(),
            PaneStatus::Exited { code: None, .. }
        ));
        std::thread::sleep(RESTART_DELAY * 2 + Duration::from_millis(100));
        assert_eq!(
            pane.contents().matches("mmux: could not start").count(),
            1,
            "contents: {:?}",
            pane.contents()
        );
        pane.kill();
    }

    #[test]
    fn resize_updates_the_screen_size() {
        let dir = cwd();
        let pane = test_pane(vec!["sleep", "10"], dir.path());
        pane.resize(10, 40);
        assert_eq!(pane.size(), (10, 40));
        pane.kill();
    }

    #[test]
    fn empty_command_uses_the_shell() {
        let resolved = resolve_command(&[], crate::config::DEFAULT_SHELL).unwrap();
        assert!(!resolved.is_empty());
        let dir = cwd();
        let pane = test_pane(vec![], dir.path());
        assert_eq!(pane.config().command, resolved);
        pane.kill();
    }

    fn query(bytes: &[u8]) -> String {
        let rows = std::num::NonZeroU16::new(24).unwrap();
        let cols = std::num::NonZeroU16::new(80).unwrap();
        let mut parser = Parser::new_with_callbacks(rows, cols, 0, PaneCallbacks::default());
        parser.process(bytes);
        parser.callbacks_mut().take_responses()
    }

    #[test]
    fn answers_cursor_position_reports() {
        assert_eq!(query(b"abc\x1b[6n"), "\x1b[1;4R");
        assert_eq!(query(b"abc\x1b[?6n"), "\x1b[?1;4;1R");
    }

    #[test]
    fn answers_status_and_capability_queries() {
        assert_eq!(query(b"\x1b[5n"), "\x1b[0n");
        assert_eq!(query(b"\x1b[c"), "\x1b[?64;1;2;6;9;15;18;21;22c");
        assert_eq!(query(b"\x1b[>c"), "\x1b[>41;370;0c");
        assert_eq!(query(b"\x1b[18t"), "\x1b[8;24;80t");
        assert_eq!(query(b"\x1b[19t"), "\x1b[9;24;80t");
    }

    #[test]
    fn answers_osc_color_queries() {
        let rows = std::num::NonZeroU16::new(24).unwrap();
        let cols = std::num::NonZeroU16::new(80).unwrap();
        let mut parser =
            Parser::new_with_callbacks(rows, cols, 0, PaneCallbacks::new(Appearance::Dark));
        parser.process(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;1;?\x07");
        let responses = parser.callbacks_mut().take_responses();
        assert!(
            responses.contains("\x1b]10;rgb:9393/a1a1/a1a1\x1b\\"),
            "{responses:?}"
        );
        assert!(
            responses.contains("\x1b]11;rgb:0000/2b2b/3636\x1b\\"),
            "{responses:?}"
        );
        assert!(
            responses.contains("\x1b]4;1;rgb:dcdc/3232/2f2f\x1b\\"),
            "{responses:?}"
        );
    }
}
