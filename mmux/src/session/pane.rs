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

use crate::clipboard;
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
    /// Lines of history the pane keeps above its screen; `0` disables it.
    pub history: u32,
}

/// What a wheel notch should do with a pane, decided by what the program
/// inside it asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelRoute {
    /// The program tracks the mouse in SGR mode, so the wheel is its input.
    SgrMouse,
    /// A full-screen program without mouse support (`less`, `vim -`): a wheel
    /// notch is the same thing as pressing the arrow keys, like xterm's
    /// `alternateScroll`.
    CursorKeys,
    /// A shell or other line-oriented program: the wheel walks the pane's own
    /// history instead.
    History,
}

/// A point in a pane's history: a line id from [`Pane::line_at`] and a column.
/// Line ids count every line that has left the screen, so they keep pointing at
/// the same text while output arrives and the view scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinePos {
    pub line: u64,
    pub column: u16,
}

impl LinePos {
    pub fn new(line: u64, column: u16) -> Self {
        Self { line, column }
    }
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
    /// Absolute line id of the first live-screen row. It grows as rows leave
    /// the screen and shrinks when a resize pulls rows back out of history.
    scrolled: u64,
}

impl PaneState {
    /// Accounts for one chunk of output: counts the lines that left the screen.
    /// Newly retained lines grow `scrollback_len`; once it is full, vt100
    /// reports each eviction through `on_scroll` instead. vt100 also advances a
    /// nonzero scrollback offset itself, including when rows are evicted, so
    /// the viewport must not be adjusted again here.
    fn settle_output(&mut self, scrollback_before: usize) {
        let scrollback_after = self.parser.screen().scrollback_len();
        let evicted = self.parser.callbacks_mut().take_evicted();
        let (retained, evicted) = if scrollback_after < scrollback_before {
            // CSI 3 J reports every discarded history row through on_scroll,
            // just like a capacity eviction. Those rows were already counted
            // when they left the screen. In a chunk containing output on both
            // sides of one clear, this is the number of newly scrolled rows:
            // pre-clear rows plus post-clear evictions, plus retained rows.
            (
                scrollback_after as u64,
                evicted.saturating_sub(scrollback_before as u64),
            )
        } else {
            ((scrollback_after - scrollback_before) as u64, evicted)
        };
        self.scrolled = self
            .scrolled
            .saturating_add(retained)
            .saturating_add(evicted);
    }

    /// Accounts for a resize. Shrinking pushes live rows into history, while
    /// growing pulls retained rows back onto the live screen; neither is the
    /// same as output scrolling or an explicit history clear.
    fn settle_resize(&mut self, scrollback_before: usize) {
        let scrollback_after = self.parser.screen().scrollback_len();
        let evicted = self.parser.callbacks_mut().take_evicted();
        if scrollback_after < scrollback_before {
            let pulled = (scrollback_before - scrollback_after) as u64;
            self.scrolled = self.scrolled.saturating_sub(pulled);
        } else {
            let retained = (scrollback_after - scrollback_before) as u64;
            self.scrolled = self
                .scrolled
                .saturating_add(retained)
                .saturating_add(evicted);
        }
    }
}

/// Answers the handful of terminal queries that interactive programs use to
/// discover capabilities. vt100 consumes these sequences without replying, so
/// replies are collected in callbacks and written back after each chunk.
#[derive(Debug)]
struct PaneCallbacks {
    responses: String,
    clipboard: Option<String>,
    evicted: u64,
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
            clipboard: None,
            evicted: 0,
            palette: theme::palette(appearance),
        }
    }

    fn take_evicted(&mut self) -> u64 {
        std::mem::take(&mut self.evicted)
    }

    fn osc_color(&mut self, code: &str, color: theme::Rgb) {
        use std::fmt::Write as _;
        let _ = write!(self.responses, "\x1b]{code};rgb:{}\x1b\\", color.xterm());
    }

    fn take_responses(&mut self) -> String {
        std::mem::take(&mut self.responses)
    }

    /// The last clipboard write from the program, decoded from its OSC 52
    /// base64. An empty string is a request to clear the clipboard.
    fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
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
    fn on_scroll(&mut self, _contents: vt100::capture::RowContents<'_>, alternate: bool) {
        if !alternate {
            self.evicted = self.evicted.saturating_add(1);
        }
    }

    fn copy_to_clipboard(&mut self, _screen: &mut Screen, _ty: &[u8], data: &[u8]) {
        let Some(bytes) = std::str::from_utf8(data).ok().and_then(clipboard::decode) else {
            return;
        };
        if let Ok(text) = String::from_utf8(bytes) {
            self.clipboard = Some(text);
        }
    }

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
        self.kill();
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
        let parser = Parser::new_with_callbacks(
            rows,
            cols,
            spec.history as usize,
            PaneCallbacks::new(spec.appearance),
        );
        let started = Self::start_process(&spec, rows.get(), cols.get());
        let pane = Arc::new(Self {
            id,
            spec,
            state: Mutex::new(PaneState {
                parser,
                status: PaneStatus::Running,
                scrolled: 0,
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

    /// Lines of history above the live screen, i.e. the pane's scroll position.
    /// `0` means the live screen is in view.
    pub fn history_offset(&self) -> usize {
        self.with_screen(vt100::Screen::scrollback)
    }

    /// The line id at `row` of the current view. Rows past the screen clamp to
    /// the last line.
    pub fn line_at(&self, row: u16) -> u64 {
        let state = self.state.lock();
        let screen = state.parser.screen();
        let offset = screen.scrollback() as u64;
        let last = u64::from(screen.size().0.get()).saturating_sub(1);
        let row = u64::from(row).min(last);
        state.scrolled.saturating_sub(offset).saturating_add(row)
    }

    /// The line id of the top visible row, so a renderer can map every row of a
    /// frame without taking the lock per row.
    pub fn first_visible_line(&self) -> u64 {
        let state = self.state.lock();
        let offset = state.parser.screen().scrollback() as u64;
        state.scrolled.saturating_sub(offset)
    }

    /// The text between two points of the pane's history, or `None` when the
    /// range covers nothing.
    ///
    /// The screen exposes its rows through the scroll offset, so the range is
    /// read a screenful at a time: a selection that reaches past the visible
    /// area - dragged with the wheel or the edge - still comes back whole.
    /// Soft-wrapped lines lose their newline because the rows carry that
    /// information, and the offset is restored before returning.
    pub fn selection_text(&self, a: LinePos, b: LinePos) -> Option<String> {
        let (start, end) = if (a.line, a.column) <= (b.line, b.column) {
            (a, b)
        } else {
            (b, a)
        };
        if start == end {
            return None;
        }
        let mut state = self.state.lock();
        let scrolled = state.scrolled;
        let (rows, cols) = {
            let (rows, cols) = state.parser.screen().size();
            (u64::from(rows.get()), cols.get())
        };
        let saved = state.parser.screen().scrollback();
        // Lines the history no longer holds cannot be read back.
        let oldest = scrolled.saturating_sub(state.parser.screen().scrollback_len() as u64);
        let mut line = start.line.max(oldest);
        if end.line < line {
            return None;
        }
        let mut text = String::new();
        while line <= end.line {
            let offset = usize::try_from(scrolled.saturating_sub(line)).unwrap_or(usize::MAX);
            state.parser.screen_mut().set_scrollback(offset);
            let viewport_start = scrolled.saturating_sub(state.parser.screen().scrollback() as u64);
            let first_row = line.saturating_sub(viewport_start);
            let last = end.line.min(line.saturating_add(rows).saturating_sub(1));
            let first_row = u16::try_from(first_row).unwrap_or(u16::MAX);
            let last_row = u16::try_from(first_row as u64 + (last - line)).unwrap_or(u16::MAX);
            let start_col = if line == start.line {
                start.column.min(cols)
            } else {
                0
            };
            let end_col = if last == end.line {
                end.column.min(cols)
            } else {
                cols
            };
            let screen = state.parser.screen();
            text.push_str(&screen.contents_between(first_row, start_col, last_row, end_col));
            // Rows carry their own soft-wrap flag, and a chunk that stops
            // mid-selection has to end like any other row: with a newline
            // unless the long line continues into the next chunk.
            if last < end.line && !screen.row_wrapped(last_row) {
                text.push('\n');
            }
            line = last + 1;
        }
        state.parser.screen_mut().set_scrollback(saved);
        Some(text)
    }

    /// Moves the pane's view through its history: positive looks further back,
    /// negative returns towards the live screen. Returns whether it moved.
    pub fn scroll_history(&self, lines: isize) -> bool {
        let mut state = self.state.lock();
        let screen = state.parser.screen_mut();
        let current = screen.scrollback();
        let target = current
            .saturating_add_signed(lines)
            .min(screen.scrollback_len());
        if target == current {
            return false;
        }
        screen.set_scrollback(target);
        true
    }

    /// Puts the live screen back in view, as typing and new output do.
    pub fn scroll_to_live(&self) -> bool {
        let mut state = self.state.lock();
        let screen = state.parser.screen_mut();
        if screen.scrollback() == 0 {
            return false;
        }
        screen.set_scrollback(0);
        true
    }

    /// Whether the program in the pane asked for SGR mouse reports, which is
    /// the only encoding mmux forwards.
    pub fn reports_sgr_mouse(&self) -> bool {
        self.with_screen(|screen| {
            screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None
                && screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr
        })
    }

    /// Where a wheel notch belongs: the program inside the pane, or the pane's
    /// own history when the program has no use for it.
    pub fn wheel_route(&self) -> WheelRoute {
        if self.reports_sgr_mouse() {
            return WheelRoute::SgrMouse;
        }
        if self.with_screen(vt100::Screen::alternate_screen) {
            WheelRoute::CursorKeys
        } else {
            WheelRoute::History
        }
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
        // Typing puts the live screen back in view, the way a terminal does.
        self.scroll_to_live();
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
            let scrollback_before = state.parser.screen().scrollback_len();
            state.parser.set_size(rows, cols);
            state.settle_resize(scrollback_before);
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
                        let (responses, clipboard) = {
                            let mut state = pane.state.lock();
                            let scrollback_before = state.parser.screen().scrollback_len();
                            state.parser.process(&buffer[..count]);
                            state.settle_output(scrollback_before);
                            let callbacks = state.parser.callbacks_mut();
                            (callbacks.take_responses(), callbacks.take_clipboard())
                        };
                        let _ = pane.events.send(SessionEvent::PaneOutput { pane: pane.id });
                        if let Some(text) = clipboard {
                            let _ = pane.events.send(SessionEvent::Clipboard {
                                pane: pane.id,
                                text,
                            });
                        }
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
            history: crate::config::DEFAULT_HISTORY,
        }
    }

    fn test_pane(command: Vec<&str>, cwd: &std::path::Path) -> Arc<Pane> {
        let (events, _) = mpsc::unbounded_channel();
        Pane::spawn(PaneId::new(1), spec(command, cwd), (24, 80), events)
    }

    fn parser_pane(rows: u16, cols: u16, history: usize) -> Pane {
        let (rows, cols) = sanitize_size(rows, cols);
        let parser = Parser::new_with_callbacks(rows, cols, history, PaneCallbacks::default());
        let (events, _) = mpsc::unbounded_channel();
        Pane {
            id: PaneId::new(1),
            spec: spec(vec!["sh"], std::path::Path::new(".")),
            state: Mutex::new(PaneState {
                parser,
                status: PaneStatus::Running,
                scrolled: 0,
            }),
            process: Mutex::new(None),
            next_generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            reopen: AtomicBool::new(false),
            events,
        }
    }

    fn process_output(pane: &Pane, bytes: &[u8]) {
        let mut state = pane.state.lock();
        let scrollback_before = state.parser.screen().scrollback_len();
        state.parser.process(bytes);
        state.settle_output(scrollback_before);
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
                history: crate::config::DEFAULT_HISTORY,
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
    fn history_scrolls_above_the_live_screen() {
        let dir = cwd();
        let pane = test_pane(
            vec!["sh", "-c", "seq 1 200 | sed 's/^/LINE-/'; sleep 30"],
            dir.path(),
        );
        assert!(
            wait_for(
                || pane.contents().contains("LINE-200"),
                Duration::from_secs(10)
            ),
            "contents: {:?}",
            pane.contents()
        );
        let live = pane.contents();
        assert!(!live.contains("LINE-1\n"), "{live}");
        assert_eq!(pane.history_offset(), 0);

        // Wheel/trackpad scrollback: the view moves into the history.
        assert!(pane.scroll_history(10));
        assert_eq!(pane.history_offset(), 10);
        assert_ne!(pane.contents(), live);
        assert!(pane.scroll_history(10_000), "clamped at the oldest line");
        assert_eq!(
            pane.history_offset(),
            pane.with_screen(vt100::Screen::scrollback_len)
        );
        assert!(
            pane.contents().starts_with("LINE-1\n"),
            "{}",
            pane.contents()
        );

        // Scrolling down stops at the live screen.
        assert!(pane.scroll_history(-10_000));
        assert_eq!(pane.history_offset(), 0);
        assert!(!pane.scroll_history(-1));

        // Typing puts the live screen back in view.
        assert!(pane.scroll_history(5));
        pane.write_input(b"\n").unwrap();
        assert_eq!(pane.history_offset(), 0);
        pane.kill();
    }

    #[test]
    fn a_scrolled_view_keeps_its_place_while_output_arrives() {
        let dir = cwd();
        let pane = test_pane(
            vec![
                "sh",
                "-c",
                "seq 1 60 | sed 's/^/FIRST-/'; sleep 5; seq 61 120 | sed 's/^/SECOND-/'; sleep 20",
            ],
            dir.path(),
        );
        assert!(
            wait_for(
                || pane.contents().contains("FIRST-60"),
                Duration::from_secs(20)
            ),
            "contents: {:?}",
            pane.contents()
        );
        // Scroll to the oldest line and remember what the user is reading.
        assert!(pane.scroll_history(10_000));
        let anchored = pane.contents();
        let before = pane.with_screen(vt100::Screen::scrollback_len);

        // More output arrives: the view must not slide forward under the reader.
        assert!(
            wait_for(
                || pane.with_screen(vt100::Screen::scrollback_len) > before + 5,
                Duration::from_secs(20)
            ),
            "no further output arrived"
        );
        assert_eq!(pane.contents(), anchored);

        // The live screen is still one scroll away.
        assert!(pane.scroll_history(-10_000));
        assert!(
            pane.contents().contains("SECOND-120"),
            "{}",
            pane.contents()
        );
        pane.kill();
    }

    #[test]
    fn selection_text_reads_past_one_screenful() {
        let dir = cwd();
        let pane = test_pane(vec!["sh", "-c", "seq 1 100; sleep 30"], dir.path());
        assert!(
            wait_for(|| pane.contents().contains("100"), Duration::from_secs(10)),
            "contents: {:?}",
            pane.contents()
        );
        // The oldest line first, then a range that reaches far past the screen.
        assert!(pane.scroll_history(10_000));
        assert_eq!(pane.line_at(0), 0);
        let text = pane
            .selection_text(LinePos::new(0, 0), LinePos::new(40, 80))
            .expect("a selection over 41 lines");
        let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.first().copied(), Some("1"), "{text:?}");
        assert_eq!(lines.len(), 41, "{text:?}");
        assert_eq!(lines.last().copied(), Some("41"), "{text:?}");

        // A single line, and a slice of one, still work.
        let one = pane
            .selection_text(LinePos::new(5, 0), LinePos::new(5, 80))
            .expect("one line");
        assert_eq!(one.trim_end(), "6");
        let slice = pane
            .selection_text(LinePos::new(5, 0), LinePos::new(5, 1))
            .expect("one column");
        assert_eq!(slice, "6");
        // An empty range selects nothing.
        assert!(
            pane.selection_text(LinePos::new(5, 3), LinePos::new(5, 3))
                .is_none()
        );
        pane.kill();
    }

    #[test]
    fn selection_text_starts_at_its_row_in_the_live_viewport() {
        let pane = parser_pane(3, 20, 10);
        process_output(&pane, b"zero\r\none\r\ntwo\r\nthree");
        assert_eq!(pane.line_at(0), 1);
        assert_eq!(pane.history_offset(), 0);

        let start = pane.line_at(1);
        let end = pane.line_at(2);
        assert_eq!(
            pane.selection_text(LinePos::new(start, 0), LinePos::new(start, 3))
                .as_deref(),
            Some("two")
        );
        assert_eq!(
            pane.selection_text(LinePos::new(start, 0), LinePos::new(end, 5))
                .as_deref(),
            Some("two\nthree")
        );
    }

    #[test]
    fn selection_text_clamps_columns_to_the_current_width() {
        let pane = parser_pane(2, 8, 10);
        process_output(&pane, b"abcd\r\nefgh");
        pane.resize(2, 4);

        assert_eq!(
            pane.selection_text(LinePos::new(0, 6), LinePos::new(1, 80))
                .as_deref(),
            Some("\nefgh")
        );
    }

    #[test]
    fn output_does_not_advance_a_scrolled_viewport_twice() {
        let pane = parser_pane(3, 20, 8);
        process_output(&pane, b"zero\r\none\r\ntwo\r\nthree\r\nfour");
        assert!(pane.scroll_history(1));
        let anchored = pane.contents();
        assert_eq!(pane.first_visible_line(), 1);

        process_output(&pane, b"\r\nfive\r\nsix");

        assert_eq!(pane.history_offset(), 3);
        assert_eq!(pane.first_visible_line(), 1);
        assert_eq!(pane.contents(), anchored);
    }

    #[test]
    fn line_ids_and_viewport_survive_scrollback_evictions() {
        let pane = parser_pane(3, 20, 4);
        process_output(&pane, b"zero\r\none\r\ntwo\r\nthree\r\nfour");
        process_output(&pane, b"\r\nfive\r\nsix");
        assert_eq!(
            pane.with_screen(vt100::Screen::scrollback_len),
            4,
            "scrollback is full"
        );
        assert!(pane.scroll_history(3));
        assert!(pane.scroll_history(-2));
        let anchored = pane.contents();
        assert_eq!(pane.first_visible_line(), 3);

        process_output(&pane, b"\r\nseven\r\neight");

        assert_eq!(pane.history_offset(), 3);
        assert_eq!(pane.first_visible_line(), 3);
        assert_eq!(pane.contents(), anchored);
        assert!(pane.scroll_to_live());
        assert_eq!(pane.line_at(0), 6);

        assert!(pane.scroll_history(4));
        process_output(&pane, b"\r\nnine");
        assert_eq!(pane.history_offset(), 4);
        assert_eq!(pane.first_visible_line(), 3);
        assert_eq!(pane.contents(), anchored);
        assert!(pane.scroll_to_live());
        assert_eq!(pane.line_at(0), 7);
    }

    #[test]
    fn wheel_route_follows_the_program_in_the_pane() {
        let dir = cwd();
        // No mouse tracking, no alternate screen: the wheel walks the history.
        let shell = test_pane(vec!["bash"], dir.path());
        assert_eq!(shell.wheel_route(), WheelRoute::History);
        assert!(!shell.reports_sgr_mouse());

        // A pager on the alternate screen scrolls on arrow keys instead.
        let pager = test_pane(
            vec!["sh", "-c", "printf '\\033[?1049h'; sleep 30"],
            dir.path(),
        );
        assert!(wait_for(
            || pager.with_screen(vt100::Screen::alternate_screen),
            Duration::from_secs(10)
        ));
        assert_eq!(pager.wheel_route(), WheelRoute::CursorKeys);

        // A program that asks for SGR mouse reports gets the wheel itself.
        let mouse = test_pane(
            vec!["sh", "-c", "printf '\\033[?1000h\\033[?1006h'; sleep 30"],
            dir.path(),
        );
        assert!(wait_for(
            || mouse.reports_sgr_mouse(),
            Duration::from_secs(10)
        ));
        assert_eq!(mouse.wheel_route(), WheelRoute::SgrMouse);

        shell.kill();
        pager.kill();
        mouse.kill();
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
    fn clearing_history_does_not_count_discarded_rows_again() {
        let pane = parser_pane(3, 20, 20);
        process_output(
            &pane,
            b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight",
        );
        let live = pane.line_at(0);
        assert_eq!(live, 5);
        assert!(pane.with_screen(vt100::Screen::scrollback_len) > 0);

        process_output(&pane, b"\x1b[3J");
        assert_eq!(pane.with_screen(vt100::Screen::scrollback_len), 0);
        assert_eq!(pane.line_at(0), live);

        process_output(&pane, b"nine\r\nten\r\n\x1b[3Jeleven\r\ntwelve");
        assert_eq!(pane.line_at(0), live + 3);
        assert!(pane.scroll_history(2));
        assert_eq!(pane.line_at(0), live + 2);
    }

    #[test]
    fn resize_accounts_for_rows_moved_into_history() {
        let pane = parser_pane(5, 20, 20);
        process_output(&pane, b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        assert_eq!(pane.line_at(0), 0);

        pane.resize(3, 20);
        assert_eq!(pane.with_screen(vt100::Screen::scrollback_len), 2);
        assert_eq!(pane.line_at(0), 2);

        pane.resize(5, 20);
        assert_eq!(pane.with_screen(vt100::Screen::scrollback_len), 0);
        assert_eq!(pane.line_at(0), 0);

        pane.resize(3, 20);
        assert_eq!(pane.line_at(0), 2);
        assert!(pane.scroll_history(2));
        assert_eq!(pane.line_at(0), 0);
        assert!(pane.contents().starts_with("one\ntwo"));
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
    fn forwards_osc_52_clipboard_writes() {
        let rows = std::num::NonZeroU16::new(24).unwrap();
        let cols = std::num::NonZeroU16::new(80).unwrap();
        let mut parser = Parser::new_with_callbacks(rows, cols, 0, PaneCallbacks::default());
        parser.process(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(
            parser.callbacks_mut().take_clipboard().as_deref(),
            Some("hello")
        );
        // A query is not a write, and an empty payload clears the clipboard.
        parser.process(b"\x1b]52;c;?\x07");
        assert_eq!(parser.callbacks_mut().take_clipboard(), None);
        parser.process(b"\x1b]52;c;\x07");
        assert_eq!(parser.callbacks_mut().take_clipboard().as_deref(), Some(""));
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
