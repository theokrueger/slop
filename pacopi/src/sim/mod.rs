//! Host simulator: the browser UI, a real-time WAV stream and a tiny HTTP API.
//!
//! The simulator runs the same `input -> state -> output` pipeline and the same
//! [`crate::dsp::Engine`] as the firmware. The browser is not a second synth: it
//! is a remote panel, and the audio it hears is rendered by this process and
//! streamed as 16-bit PCM.
//!
//! Endpoints:
//!
//! | Route | Purpose |
//! | --- | --- |
//! | `GET /` | the SH-101-style panel ([`page.html`](page.html)) |
//! | `GET /panel` | control inventory: groups, parameters, switches, keys |
//! | `GET /board` | physical placement of every panel part (from the PCB) |
//! | `GET /state` | JSON: session ID, every control, the patch/sequence, output |
//! | `GET /control?...` | drive the panel; returns the refreshed snapshot |
//! | `GET /audio.wav` | chunked 48 kHz mono PCM from the shared engine |
//! | `GET /bank` | download the 1280-byte instrument bank |
//! | `GET /bank.json` | the bank as human-readable JSON |
//!
//! Threads: one audio thread renders blocks into a bounded ring, one control
//! thread ticks at 1 kHz, and the accept loop spawns a bounded number of
//! connection workers. No async runtime, no `serde`, no extra crates.

use std::collections::{VecDeque, hash_map::RandomState};
use std::fmt::Write as _;
use std::hash::BuildHasher;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::string::{String, ToString};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::vec::Vec;

use crate::bank::{BPM_MAX, BPM_MIN, Bank, GlobalSettings};
use crate::dsp::{SAMPLE_RATE, dac_to_i16};
use crate::input::{
    ButtonId, ControlGroup, KEY_COUNT, KnobId, PanelState, SEQUENCER_MEASURES, SEQUENCER_STEPS,
    STEP_BUTTONS, SwitchId, SwitchPosition, key_is_black, key_midi, key_name, sim_input::SimInput,
};
use crate::output::sim_output::{SimOutput, encode_pcm_le, wav_header};
use crate::output::{Output, OutputState};
use crate::params::ParamId;
use crate::sequence::SEQ_STEPS;
use crate::state::{Arp, CONTROL_RATE, Keys, PanelNotice, State};

/// Default listen address: every interface, port 8080.
pub const DEFAULT_ADDR: &str = "0.0.0.0:8080";

/// Control-loop period, 1 kHz, matching [`CONTROL_RATE`].
const CONTROL_PERIOD: Duration = Duration::from_micros(1_000);

/// Samples per audio block (~10.7 ms at 48 kHz).
const AUDIO_BLOCK: usize = 512;

/// PCM backlog kept in the stream ring (~85 ms).
const RING_SAMPLES: usize = 4096;

/// Default bank file next to the simulator.
pub const BANK_FILE: &str = "pacopi.bank";

const MAX_CONNECTIONS: usize = 32;
// Leave some connection workers available for panel requests.
const MAX_AUDIO_CLIENTS: usize = 16;
const MAX_HEADER_BYTES: usize = 8192;
const READ_TIMEOUT: Duration = Duration::from_millis(500);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const PAGE: &str = include_str!("page.html");
/// Generated PCB placement in millimetres, with the board origin at top-left.
const BOARD_LAYOUT: &str = include_str!("board_layout.json");
const HTML: &str = "text/html; charset=utf-8";
const JSON: &str = "application/json";
const TEXT: &str = "text/plain; charset=utf-8";
const OCTET: &str = "application/octet-stream";

/// Serve the simulator until killed, using `PACOPI_BANK` or `pacopi.bank`.
pub fn run(addr: &str) -> io::Result<()> {
    run_with_bank(addr, None)
}

/// Serve with an explicit bank path (`None` = default / `PACOPI_BANK`).
pub fn run_with_bank(addr: &str, bank_path: Option<PathBuf>) -> io::Result<()> {
    let bank_path = bank_path.or_else(|| {
        std::env::var("PACOPI_BANK")
            .ok()
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(BANK_FILE)))
    });
    let clients = Arc::new(AtomicUsize::new(0));
    let sim = Arc::new(Mutex::new(Sim::new(bank_path)));
    {
        let mut guard = sim.lock().unwrap();
        guard.clients = Some(Arc::clone(&clients));
    }
    let ring = Arc::new(AudioRing::new(RING_SAMPLES));

    {
        let sim = sim.lock().unwrap();
        std::println!(
            "pacopi sim: {} instrument(s), {} sequence step(s)/track, bank {}",
            crate::dsp::MAX_VOICES,
            SEQ_STEPS,
            sim.bank_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<memory>".to_string())
        );
        std::eprintln!("{}", sim.load_note);
    }

    // Audio thread: renders the shared engine into the ring at real time.
    {
        let sim = Arc::clone(&sim);
        let ring = Arc::clone(&ring);
        let clients = Arc::clone(&clients);
        std::thread::spawn(move || audio_loop(sim, ring, clients));
    }

    // Control thread: 1 kHz state/sequencer clock.
    {
        let sim = Arc::clone(&sim);
        std::thread::spawn(move || control_loop(sim));
    }

    let listener = TcpListener::bind(addr)?;
    let port = addr.rsplit_once(':').map_or(addr, |(_, port)| port);
    std::println!("pacopi sim: listening on {addr} -> http://127.0.0.1:{port}  (Ctrl-C to stop)");
    std::println!("audio: http://127.0.0.1:{port}/audio.wav");

    let connections = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let stream = stream?;
        let Some(connection) = ClientSlot::try_acquire(&connections, MAX_CONNECTIONS) else {
            continue;
        };
        let sim = Arc::clone(&sim);
        let ring = Arc::clone(&ring);
        let clients = Arc::clone(&clients);
        std::thread::spawn(move || {
            let _connection = connection;
            let _ = stream.set_nodelay(true);
            match handle_conn(stream, sim, ring, clients) {
                Err(err)
                    if !matches!(
                        err.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    std::eprintln!("sim: connection error: {err}");
                }
                _ => {}
            }
        });
    }
    Ok(())
}

/// Count a connection only for the lifetime of its worker or audio stream.
struct ClientSlot(Arc<AtomicUsize>);

impl ClientSlot {
    fn try_acquire(count: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut active = count.load(Ordering::Relaxed);
        while active < limit {
            match count.compare_exchange_weak(
                active,
                active + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(Arc::clone(count))),
                Err(actual) => active = actual,
            }
        }
        None
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The live instrument.
struct Sim {
    input: crate::input::Input<SimInput>,
    state: State,
    output: Output<SimOutput>,
    bank_path: Option<PathBuf>,
    load_note: String,
    /// Identifies the server session in which `ticks` is meaningful.
    session_id: u64,
    ticks: u64,
    /// Incremented by LOAD / instrument select; the simulator resyncs its
    /// virtual knobs when it changes.
    synced_epoch: u32,
    /// Set by [`run_with_bank`] so `/state` can report active audio streams.
    clients: Option<Arc<AtomicUsize>>,
}

impl Sim {
    fn new(bank_path: Option<PathBuf>) -> Self {
        let (bank, load_note) = load_bank(bank_path.as_deref());
        let mut backend = SimInput::with_patch(&bank.patches[0]);
        sync_global_knobs(&mut backend, bank.global);
        let mut input = crate::input::Input::new(backend);
        let mut state = State::with_bank(bank);
        let panel = input.update();
        state.note_panel_synced(panel);
        state.update(panel);
        let mut output = Output::new(SimOutput::null());
        output.apply(OutputState::derive(&state));
        Self {
            input,
            state,
            output,
            bank_path,
            load_note,
            session_id: RandomState::new().hash_one(()),
            ticks: 0,
            synced_epoch: 0,
            clients: None,
        }
    }

    /// One control tick. `dt = 0` processes edges without advancing time.
    fn tick(&mut self, dt: f32) {
        let mut panel = self.input.update();
        if panel.buttons.is_pressed(ButtonId::Load)
            && !self.state.panel.buttons.is_pressed(ButtonId::Load)
        {
            // Unlike the hardware, the simulator can move its Master/BPM pots.
            // Do it before State reads them, so they don't overwrite the recall.
            sync_global_knobs(self.input.backend_mut(), self.state.saved.global);
            panel = self.input.update();
        }
        self.state.tick(panel, dt);

        self.sync_epoch_now();

        if let Some(bank) = self.state.save_requested.take() {
            let ok = self.persist(&bank);
            self.state.complete_save(bank, ok);
        }

        self.output.apply(OutputState::derive(&self.state));
        if dt > 0.0 {
            self.ticks = self.ticks.wrapping_add(1);
        }
    }

    /// Move the virtual pots to a recalled patch and disarm takeover.
    fn sync_epoch_now(&mut self) {
        if self.state.parameter_epoch == self.synced_epoch {
            return;
        }
        self.synced_epoch = self.state.parameter_epoch;
        let patch = self.state.patch();
        self.input.backend_mut().sync_patch(patch);
        let panel = self.input.update();
        self.state.note_panel_synced(panel);
    }

    fn persist(&self, bank: &Bank) -> bool {
        let Some(path) = &self.bank_path else {
            return true;
        };
        let bytes = bank.to_bytes();
        match save_bank(path, &bytes) {
            Ok(()) => {
                std::println!("sim: saved {} ({} bytes)", path.display(), bytes.len());
                true
            }
            Err(err) => {
                std::eprintln!("sim: could not save {}: {err}", path.display());
                false
            }
        }
    }

    fn panel(&self) -> PanelState {
        self.input.panel()
    }

    /// Apply a `/control` query string. Unknown pairs are ignored.
    fn apply_control(&mut self, query: &str) {
        let mut pulses: Vec<ButtonId> = Vec::new();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (key, value) = match pair.split_once('=') {
                Some((key, value)) => (key, value),
                None => continue,
            };
            self.apply_pair(key, value, &mut pulses);
        }
        for button in pulses {
            self.input.backend_mut().set_button(button, true);
            self.tick(0.0);
            self.input.backend_mut().set_button(button, false);
            self.tick(0.0);
        }
        self.tick(0.0);
    }

    fn apply_pair(&mut self, key: &str, value: &str, pulses: &mut Vec<ButtonId>) {
        // Shorthand scalar settings.
        match key {
            "save" | "load" | "play" | "arp" | "hold" => {
                if let Some(button) = ButtonId::from_name(key)
                    && parse_truthy(value)
                {
                    pulses.push(button);
                }
                return;
            }
            "cursor" => {
                if let Ok(cursor) = value.parse::<usize>() {
                    self.state.sequencer.cursor = cursor.min(STEP_BUTTONS - 1);
                }
                return;
            }
            "step" => {
                if let Ok(step) = value.parse::<usize>() {
                    self.state.toggle_step(step);
                }
                return;
            }
            "transpose" => {
                if let Ok(t) = value.parse::<i8>() {
                    self.state.transpose = t.clamp(-1, 1);
                }
                return;
            }
            "octave" => {
                if let Ok(o) = value.parse::<i8>() {
                    let o = o.clamp(-1, 1);
                    self.input
                        .backend_mut()
                        .set_button(ButtonId::OctaveUp, o > 0);
                    self.input
                        .backend_mut()
                        .set_button(ButtonId::OctaveDown, o < 0);
                }
                return;
            }
            "key_transpose" => {
                if let Ok(t) = value.parse::<i8>() {
                    self.state.key_transpose = t.rem_euclid(12);
                }
                return;
            }
            "master" => {
                if let Ok(v) = value.parse::<f32>()
                    && v.is_finite()
                {
                    self.input.backend_mut().set_knob(KnobId::Master, v);
                }
                return;
            }
            "arp_mode" => {
                if let Ok(v) = value.parse::<u8>() {
                    self.state.bank.global.arp_mode = v.min(3);
                }
                return;
            }
            "arp_octaves" => {
                if let Ok(v) = value.parse::<u8>() {
                    self.state.bank.global.arp_octaves = v.clamp(1, 4);
                }
                return;
            }
            "seq_division" => {
                if let Ok(v) = value.parse::<u8>() {
                    self.state.bank.global.seq_division = v.clamp(1, 8);
                }
                return;
            }
            "midi_channel" => {
                if let Ok(v) = value.parse::<u8>() {
                    self.state.bank.global.midi_channel = v.clamp(1, 16);
                }
                return;
            }
            "panic" => {
                self.input.backend_mut().release_all_buttons();
                // Releasing physical keys alone leaves a HOLD chord latched.
                self.state.keys = Keys::default();
                self.state.arp = Arp::default();
                return;
            }
            _ => {}
        }

        let Some((kind, name)) = key.split_once('.') else {
            return;
        };
        match kind {
            "knob" | "param" => {
                let knob = KnobId::from_name(name).or_else(|| {
                    if kind == "param" {
                        ParamId::from_name(name).map(KnobId::from_param)
                    } else {
                        None
                    }
                });
                if let Some(knob) = knob
                    && let Ok(position) = value.parse::<f32>()
                    && position.is_finite()
                {
                    self.input.backend_mut().set_knob(knob, position);
                    if let Some(param) = knob.param() {
                        self.state.arm_virtual_pot(param);
                    }
                }
            }
            "switch" => {
                if let Some(switch) = SwitchId::from_name(name) {
                    match value {
                        "flip" | "toggle" => self.input.backend_mut().flip_switch(switch),
                        _ => self
                            .input
                            .backend_mut()
                            .set_switch(switch, SwitchPosition::from_bool(parse_truthy(value))),
                    }
                }
            }
            "button" | "key" => {
                if let Some(button) = ButtonId::from_name(name) {
                    if value == "press" {
                        self.input.backend_mut().set_button(button, true);
                    } else if value == "release" {
                        self.input.backend_mut().set_button(button, false);
                    } else {
                        self.input
                            .backend_mut()
                            .set_button(button, parse_truthy(value));
                    }
                }
            }
            "seq" => self.apply_sequence(name, value),
            _ => {}
        }
    }

    /// `seq.<track>.<step>=<note>` and friends.
    fn apply_sequence(&mut self, name: &str, value: &str) {
        let mut parts = name.split('.');
        let Some(track) = parts.next().and_then(|s| s.parse::<usize>().ok()) else {
            return;
        };
        if !(1..=crate::dsp::MAX_VOICES).contains(&track) {
            return;
        }
        let track = track - 1;
        let Some(field) = parts.next() else {
            return;
        };
        let rest = parts.next();
        match field {
            "length" => {
                if let Ok(len) = value.parse::<usize>() {
                    self.state.bank.sequences[track].length = len.clamp(1, SEQ_STEPS) as u8;
                }
            }
            "gate" => {
                if let Ok(gate) = value.parse::<f32>() {
                    self.state.bank.sequences[track].gate = gate.clamp(0.05, 1.0);
                }
            }
            "clear" => {
                if parse_truthy(value) {
                    self.state.clear_sequence();
                }
            }
            "tie" | "accent" => {
                if let Some(step) = rest.and_then(|s| s.parse::<usize>().ok()) {
                    let mut entry = self.state.bank.sequences[track].get(step);
                    if field == "tie" {
                        entry.set_tie(parse_truthy(value));
                    } else {
                        entry.set_accent(parse_truthy(value));
                    }
                    self.state.bank.sequences[track].set(step, entry);
                }
            }
            _ => {
                if let Ok(step) = field.parse::<usize>()
                    && step < SEQ_STEPS
                {
                    match value {
                        "rest" | "r" | "-" => {
                            self.state.bank.sequences[track].set_rest(step);
                        }
                        _ => {
                            if let Some(note) = parse_note(value) {
                                self.state.bank.sequences[track].set_note(step, note);
                            }
                        }
                    }
                }
            }
        }
    }

    fn snapshot_json(&self) -> String {
        let clients = self
            .clients
            .as_ref()
            .map(|clients| clients.load(Ordering::Relaxed))
            .unwrap_or(0);
        snapshot_json(
            &self.state,
            &self.panel(),
            self.output.state(),
            self.session_id,
            self.ticks,
            clients,
        )
    }
}

fn sync_global_knobs(input: &mut SimInput, global: GlobalSettings) {
    input.set_knob(KnobId::Master, global.master_volume);
    input.set_knob(KnobId::Bpm, (global.bpm - BPM_MIN) / (BPM_MAX - BPM_MIN));
}

/// Write a new file beside the bank, then replace it in one rename.
fn save_bank(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);
    let (tmp, mut file) = loop {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(std::format!(".pacopi-bank-{}-{id}.tmp", std::process::id()));
        if tmp == path {
            continue;
        }
        match std::fs::File::create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = written.and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Load a bank, falling back to the factory image.
fn load_bank(path: Option<&Path>) -> (Bank, String) {
    let Some(path) = path else {
        return (Bank::factory(), "sim: using factory bank".to_string());
    };
    match std::fs::read(path) {
        Ok(bytes) => match Bank::from_bytes(&bytes) {
            Some(bank) => (bank, std::format!("sim: loaded {}", path.display())),
            None => (
                Bank::factory(),
                std::format!(
                    "sim: {} is corrupt or from another version; using factory bank",
                    path.display()
                ),
            ),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => (
            Bank::factory(),
            std::format!("sim: no {} yet; using factory bank", path.display()),
        ),
        Err(err) => (
            Bank::factory(),
            std::format!(
                "sim: cannot read {}: {err}; using factory bank",
                path.display()
            ),
        ),
    }
}

fn control_loop(sim: Arc<Mutex<Sim>>) {
    let mut next = Instant::now();
    let mut last_log = Instant::now();
    loop {
        {
            let mut sim = sim.lock().unwrap();
            sim.tick(1.0 / CONTROL_RATE);
        }
        next += CONTROL_PERIOD;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now.duration_since(next) > Duration::from_millis(5) {
            next = now;
        }

        if last_log.elapsed() >= Duration::from_secs(5) {
            last_log = Instant::now();
            let sim = sim.lock().unwrap();
            let out = sim.output.state();
            std::println!(
                "sim: tick {} sel={} notes={} play={} voices={}",
                sim.ticks,
                out.selected + 1,
                out.active_notes
                    .iter()
                    .filter(|n| **n != crate::sequence::Step::REST)
                    .count(),
                out.playing,
                out.active_voices()
            );
        }
    }
}

/// Bounded PCM history shared by the audio thread and WAV clients.
struct AudioRing {
    buffer: Mutex<AudioBuffer>,
    ready: Condvar,
    capacity: usize,
}

struct AudioBuffer {
    samples: VecDeque<i16>,
    /// Absolute sample number of the next write.
    next: u64,
}

/// Absolute sample number of a client's next read.
struct AudioCursor(u64);

impl AudioRing {
    fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            buffer: Mutex::new(AudioBuffer {
                samples: VecDeque::with_capacity(capacity),
                next: 0,
            }),
            ready: Condvar::new(),
            capacity,
        }
    }

    /// Join at the live edge, without replaying any previous client's backlog.
    fn subscribe(&self) -> AudioCursor {
        AudioCursor(self.buffer.lock().unwrap().next)
    }

    fn push_codes(&self, codes: &[u16]) {
        let mut buffer = self.buffer.lock().unwrap();
        for code in codes {
            if buffer.samples.len() == self.capacity {
                buffer.samples.pop_front();
            }
            buffer.samples.push_back(dac_to_i16(*code));
        }
        buffer.next += codes.len() as u64;
        self.ready.notify_all();
    }

    /// Read at the client's cursor. If it fell behind, skip only the samples
    /// already overwritten by the producer. Other clients are unaffected.
    fn read(&self, cursor: &mut AudioCursor, out: &mut [i16], timeout: Duration) -> usize {
        let buffer = self.buffer.lock().unwrap();
        let (buffer, _) = self
            .ready
            .wait_timeout_while(buffer, timeout, |buffer| cursor.0 == buffer.next)
            .unwrap();
        let oldest = buffer.next - buffer.samples.len() as u64;
        cursor.0 = cursor.0.max(oldest);
        let start = (cursor.0 - oldest) as usize;
        let len = out.len().min(buffer.samples.len() - start);
        for (dst, sample) in out[..len]
            .iter_mut()
            .zip(buffer.samples.range(start..start + len))
        {
            *dst = *sample;
        }
        cursor.0 += len as u64;
        len
    }
}

fn audio_loop(sim: Arc<Mutex<Sim>>, ring: Arc<AudioRing>, clients: Arc<AtomicUsize>) {
    let block_duration =
        Duration::from_nanos((AUDIO_BLOCK as u64 * 1_000_000_000) / SAMPLE_RATE as u64);
    let mut next = Instant::now();
    let mut codes = [2048u16; AUDIO_BLOCK];

    loop {
        if clients.load(Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_millis(20));
            next = Instant::now();
            continue;
        }

        {
            let mut sim = sim.lock().unwrap();
            sim.output.render(&mut codes);
        }
        ring.push_codes(&codes);

        next += block_duration;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now.duration_since(next) > block_duration * 4 {
            // Stalled (debugger, loaded machine): resync instead of bursting.
            next = now;
        }
    }
}

/// Read just one complete HTTP header block under a single time budget.
fn read_headers<'a>(
    stream: &mut TcpStream,
    buf: &'a mut [u8],
    deadline: Instant,
) -> io::Result<Option<&'a [u8]>> {
    let mut used: usize = 0;
    while used < buf.len() {
        stream.set_read_timeout(Some(time_remaining(deadline)?))?;
        match stream.read(&mut buf[used..]) {
            Ok(0) if used == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                // The terminator can start in the previous read.
                let start = used.saturating_sub(3);
                used += n;
                if let Some(end) = buf[start..used].windows(4).position(|w| w == b"\r\n\r\n") {
                    return Ok(Some(&buf[..start + end + 4]));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

/// One request per connection; `Connection: close` keeps bookkeeping trivial.
fn handle_conn(
    mut stream: TcpStream,
    sim: Arc<Mutex<Sim>>,
    ring: Arc<AudioRing>,
    clients: Arc<AtomicUsize>,
) -> io::Result<()> {
    let mut buf = [0u8; MAX_HEADER_BYTES];
    let headers = match read_headers(&mut stream, &mut buf, Instant::now() + READ_TIMEOUT) {
        Ok(Some(headers)) => headers,
        Ok(None) => return Ok(()),
        Err(err) => {
            let (status, message) = match err.kind() {
                io::ErrorKind::InvalidData => {
                    ("431 Request Header Fields Too Large", "headers too large\n")
                }
                io::ErrorKind::UnexpectedEof => ("400 Bad Request", "incomplete headers\n"),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    ("408 Request Timeout", "request timed out\n")
                }
                _ => return Err(err),
            };
            return respond(&mut stream, status, TEXT, message.as_bytes());
        }
    };
    let line_end = headers.windows(2).position(|w| w == b"\r\n").unwrap();
    let mut parts = core::str::from_utf8(&headers[..line_end])
        .unwrap_or_default()
        .split(' ');
    let method = parts.next().filter(|method| !method.is_empty());
    let target = parts
        .next()
        .filter(|target| target.starts_with('/') && !target.bytes().any(|b| b.is_ascii_control()));
    let (Some(method), Some(target), Some("HTTP/1.1" | "HTTP/1.0"), None) =
        (method, target, parts.next(), parts.next())
    else {
        return respond(
            &mut stream,
            "400 Bad Request",
            TEXT,
            b"invalid request line\n",
        );
    };
    if method != "GET" {
        return respond(&mut stream, "405 Method Not Allowed", TEXT, b"only GET\n");
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    match path {
        "/" | "/index.html" => respond(&mut stream, "200 OK", HTML, PAGE.as_bytes()),
        "/panel" => respond(&mut stream, "200 OK", JSON, inventory_json().as_bytes()),
        "/board" => respond(&mut stream, "200 OK", JSON, BOARD_LAYOUT.as_bytes()),
        "/state" => {
            let body = {
                let sim = sim.lock().unwrap();
                sim.snapshot_json()
            };
            respond(&mut stream, "200 OK", JSON, body.as_bytes())
        }
        "/control" => {
            let body = {
                let mut sim = sim.lock().unwrap();
                sim.apply_control(query);
                sim.snapshot_json()
            };
            respond(&mut stream, "200 OK", JSON, body.as_bytes())
        }
        "/audio.wav" => stream_audio(stream, ring, clients),
        "/bank" => {
            let bytes = {
                let sim = sim.lock().unwrap();
                sim.state.bank.to_bytes()
            };
            respond_download(&mut stream, "pacopi.bank", &bytes)
        }
        "/bank.json" => {
            let body = {
                let sim = sim.lock().unwrap();
                bank_json(&sim.state.bank)
            };
            respond(&mut stream, "200 OK", JSON, body.as_bytes())
        }
        "/health" => respond(&mut stream, "200 OK", TEXT, b"ok\n"),
        _ => respond(&mut stream, "404 Not Found", TEXT, b"not found\n"),
    }
}

fn stream_audio(
    mut stream: TcpStream,
    ring: Arc<AudioRing>,
    clients: Arc<AtomicUsize>,
) -> io::Result<()> {
    let mut cursor = ring.subscribe();
    let Some(_client) = ClientSlot::try_acquire(&clients, MAX_AUDIO_CLIENTS) else {
        return respond(
            &mut stream,
            "503 Service Unavailable",
            TEXT,
            b"too many audio clients\n",
        );
    };
    write_parts(
        &mut stream,
        &[b"HTTP/1.1 200 OK\r\n\
           Content-Type: audio/wav\r\n\
           Cache-Control: no-store\r\n\
           Transfer-Encoding: chunked\r\n\
           Connection: close\r\n\r\n"],
    )?;
    // The WAV header is body bytes, so it must be a chunk too.
    write_chunk(&mut stream, &wav_header(SAMPLE_RATE as u32, None))?;

    let mut pcm = [0; AUDIO_BLOCK];
    let mut bytes = [0; 2 * AUDIO_BLOCK];
    loop {
        let n = ring.read(&mut cursor, &mut pcm, Duration::from_millis(150));
        if n != 0 {
            write_chunk(&mut stream, encode_pcm_le(&pcm[..n], &mut bytes))?;
        }
    }
}

fn write_chunk(stream: &mut TcpStream, body: &[u8]) -> io::Result<()> {
    const HEADER_SIZE: usize = 2 * size_of::<usize>() + 2;
    let mut header = [0; HEADER_SIZE];
    let mut remaining = &mut header[..];
    write!(remaining, "{:X}\r\n", body.len())?;
    let len = HEADER_SIZE - remaining.len();
    write_parts(stream, &[&header[..len], body, b"\r\n"])
}

fn time_remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

/// One deadline for a whole response (or for one chunk of a live stream).
fn write_parts(stream: &mut TcpStream, parts: &[&[u8]]) -> io::Result<()> {
    let deadline = Instant::now() + WRITE_TIMEOUT;
    for mut part in parts.iter().copied() {
        while !part.is_empty() {
            stream.set_write_timeout(Some(time_remaining(deadline)?))?;
            match stream.write(part) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => part = &part[n..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    let header = std::format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    write_parts(stream, &[header.as_bytes(), body])
}

fn respond_download(stream: &mut TcpStream, name: &str, body: &[u8]) -> io::Result<()> {
    let header = std::format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {OCTET}\r\n\
         Content-Length: {}\r\n\
         Content-Disposition: attachment; filename=\"{name}\"\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    write_parts(stream, &[header.as_bytes(), body])
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

fn fmt_f32(value: f32) -> String {
    if value.is_finite() {
        std::format!("{value:.4}")
    } else {
        "0".to_string()
    }
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str("\\u00");
                let _ = write!(out, "{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// The control inventory, so the page builds itself from the same ids the
/// backends use instead of hard-coding a second copy.
pub fn inventory_json() -> String {
    let mut groups = String::new();

    for group in ControlGroup::ALL
        .into_iter()
        .filter(|group| *group != ControlGroup::Keys)
    {
        let mut controls = String::new();
        for knob in KnobId::in_group(group) {
            if !controls.is_empty() {
                controls.push(',');
            }
            if let Some(param) = knob.param() {
                let spec = param.spec();
                let (lo, hi) = spec.curve.bounds();
                let options: Vec<String> = spec
                    .options
                    .iter()
                    .map(|option| std::format!("\"{}\"", json_escape(option)))
                    .collect();
                let _ = write!(
                    controls,
                    concat!(
                        "{{\"kind\":\"param\",\"name\":\"{}\",\"label\":\"{}\",\"group\":\"{}\",",
                        "\"unit\":\"{:?}\",\"curve\":\"{}\",\"min\":{},\"max\":{},",
                        "\"default\":{},\"options\":[{}]}}"
                    ),
                    spec.name,
                    json_escape(spec.label),
                    group.name(),
                    spec.unit,
                    spec.curve.kind(),
                    fmt_f32(lo),
                    fmt_f32(hi),
                    fmt_f32(spec.default),
                    options.join(",")
                );
            } else if knob.is_master() {
                let _ = write!(
                    controls,
                    "{{\"kind\":\"master\",\"name\":\"master\",\"label\":\"MASTER\",\"group\":\"{}\",\"default\":0.8}}",
                    group.name()
                );
            } else if knob.is_bpm() {
                let _ = write!(
                    controls,
                    "{{\"kind\":\"bpm\",\"name\":\"bpm\",\"label\":\"BPM\",\"group\":\"{}\",\"default\":0.4}}",
                    group.name()
                );
            } else {
                let _ = write!(
                    controls,
                    "{{\"kind\":\"bend\",\"name\":\"{}\",\"label\":\"{}\",\"group\":\"{}\",\"default\":0.5}}",
                    knob.name(),
                    if knob == KnobId::BendX {
                        "BEND X"
                    } else {
                        "BEND Y"
                    },
                    group.name()
                );
            }
        }
        for switch in SwitchId::in_group(group) {
            if !controls.is_empty() {
                controls.push(',');
            }
            let label = match switch {
                SwitchId::ArpEnabled => "ARP",
                SwitchId::Hold => "HOLD",
                SwitchId::BendLfo => "BEND LFO",
            };
            let _ = write!(
                controls,
                "{{\"kind\":\"switch\",\"name\":\"{}\",\"label\":\"{}\"}}",
                switch.name(),
                label
            );
        }
        for button in ButtonId::in_group(group) {
            if !controls.is_empty() {
                controls.push(',');
            }
            match button.step_index() {
                Some(step) => {
                    let _ = write!(
                        controls,
                        "{{\"kind\":\"step\",\"name\":\"{}\",\"step\":{}}}",
                        button.name(),
                        step
                    );
                }
                None => {
                    let label = match button {
                        ButtonId::Save => "SAVE",
                        ButtonId::Load => "LOAD",
                        ButtonId::Play => "PLAY",
                        ButtonId::Arp => "ARP",
                        ButtonId::Hold => "HOLD",
                        ButtonId::Transpose => "TRANSPOSE",
                        ButtonId::OctaveUp => "OCT +",
                        ButtonId::OctaveDown => "OCT -",
                        ButtonId::SeqClear => "CLEAR",
                        _ => button.name(),
                    };
                    let _ = write!(
                        controls,
                        "{{\"kind\":\"button\",\"name\":\"{}\",\"label\":\"{}\"}}",
                        button.name(),
                        label
                    );
                }
            }
        }
        let _ = write!(
            groups,
            "{{\"name\":\"{}\",\"label\":\"{}\",\"controls\":[{}]}}",
            group.name(),
            group.label(),
            controls
        );
        groups.push(',');
    }
    // Remove the trailing comma left by the loop.
    if groups.ends_with(',') {
        groups.pop();
    }

    let keys: Vec<String> = (0..KEY_COUNT)
        .map(|index| {
            let name = ButtonId::from_index(index)
                .map(|button| button.name())
                .unwrap_or_default();
            std::format!(
                "{{\"name\":\"{}\",\"label\":\"{}\",\"black\":{},\"midi\":{}}}",
                name,
                key_name(index),
                key_is_black(index),
                crate::input::key_midi(index)
            )
        })
        .collect();

    std::format!(
        concat!(
            "{{\"groups\":[{}],\"keys\":[{}],",
            "\"sequencer\":{{\"steps\":{},\"page_steps\":{},",
            "\"measures\":{},\"steps_per_measure\":{}}},",
            "\"instrument_count\":{},\"arp_modes\":[\"up\",\"down\",\"updown\",\"random\"],",
            "\"arp_octaves\":[1,2,3,4],\"transposes\":[\"L\",\"M\",\"H\"],",
            "\"note_names\":[\"C\",\"C#\",\"D\",\"D#\",\"E\",\"F\",\"F#\",\"G\",\"G#\",\"A\",\"A#\",\"B\"]}}"
        ),
        groups,
        keys.join(","),
        SEQ_STEPS,
        STEP_BUTTONS,
        SEQUENCER_MEASURES,
        SEQUENCER_STEPS,
        crate::dsp::MAX_VOICES
    )
}

fn snapshot_json(
    state: &State,
    panel: &PanelState,
    out: &OutputState,
    session_id: u64,
    ticks: u64,
    audio_clients: usize,
) -> String {
    let mut json = String::with_capacity(16_384);

    let buttons: Vec<String> = panel
        .buttons
        .pressed()
        .map(|button| std::format!("\"{}\"", button.name()))
        .collect();
    let keys: Vec<String> = panel
        .buttons
        .key_indices()
        .map(|index| std::format!("\"{}\"", key_name(index)))
        .collect();

    let switches: Vec<String> = SwitchId::ALL
        .into_iter()
        .map(|id| std::format!("\"{}\":{}", id.name(), panel.switches.is_on(id)))
        .collect();
    let knobs: Vec<String> = KnobId::ALL
        .into_iter()
        .map(|id| std::format!("\"{}\":{}", id.name(), fmt_f32(panel.knobs.normalized(id))))
        .collect();
    let params_norm: Vec<String> = ParamId::ALL
        .into_iter()
        .map(|param| std::format!("\"{}\":{}", param.name(), fmt_f32(state.patch().get(param))))
        .collect();
    let params: Vec<String> = ParamId::ALL
        .into_iter()
        .map(|param| {
            std::format!(
                "\"{}\":{}",
                param.name(),
                fmt_f32(state.patch().mapped(param))
            )
        })
        .collect();

    let instruments: Vec<String> = (0..crate::dsp::MAX_VOICES)
        .map(|i| {
            let patch = state.bank.patches[i];
            let decision = state.decisions[i];
            std::format!(
                concat!(
                    "{{\"index\":{},\"enabled\":{},\"gate\":{},\"note\":{},\"note_hz\":{},",
                    "\"volume\":{},\"cutoff_hz\":{},\"resonance\":{},\"decay_s\":{},",
                    "\"sequence_notes\":{},\"sequence_length\":{}}}"
                ),
                i + 1,
                state.enabled[i],
                out.voices[i].gate,
                decision.note,
                fmt_f32(out.voices[i].note_hz),
                fmt_f32(patch.mapped(ParamId::Volume)),
                fmt_f32(out.voices[i].cutoff_hz),
                fmt_f32(patch.mapped(ParamId::Resonance)),
                fmt_f32(out.voices[i].decay_s),
                state.bank.sequences[i].note_count(),
                state.bank.sequences[i].loop_len()
            )
        })
        .collect();

    let sequences: Vec<String> = state
        .bank
        .sequences
        .iter()
        .map(|sequence| {
            let steps: Vec<String> = sequence.steps[..SEQ_STEPS]
                .iter()
                .map(|step| {
                    std::format!(
                        "{{\"n\":{},\"r\":{},\"t\":{},\"a\":{}}}",
                        if step.is_rest() { 255 } else { step.note },
                        step.is_rest(),
                        step.tie(),
                        step.accent()
                    )
                })
                .collect();
            std::format!(
                "{{\"length\":{},\"gate\":{},\"steps\":[{}]}}",
                sequence.loop_len(),
                fmt_f32(sequence.gate),
                steps.join(",")
            )
        })
        .collect();

    let voices: Vec<String> = (0..crate::dsp::MAX_VOICES)
        .map(|i| {
            let v = &out.voices[i];
            std::format!(
                "{{\"gate\":{},\"note\":{},\"hz\":{},\"volume\":{},\"glide_s\":{}}}",
                v.gate,
                out.active_notes[i],
                fmt_f32(v.note_hz),
                fmt_f32(v.volume),
                fmt_f32(v.glide_s)
            )
        })
        .collect();

    let step_lamps = crate::lamps::steps(
        &state.bank.sequences[state.selected],
        key_midi(out.seq_focus),
        usize::from(out.step[0]),
        out.playing,
    )
    .map(|brightness| brightness.to_string())
    .join(",");
    let save_status = match state.panel_notice() {
        Some(PanelNotice::Saving) => "SAVING",
        Some(PanelNotice::Saved) => "SAVED",
        Some(PanelNotice::SaveFailed) => "SAVE FAILED",
        _ => "",
    };
    let _ = write!(
        json,
        concat!(
            "{{\"mode\":\"sim\",\"session_id\":\"{:016x}\",\"ticks\":{},\"audio_clients\":{},",
            "\"save_status\":\"{}\",\"step_lamps\":[{}],",
            "\"selected\":{},\"instrument_count\":{},",
            "\"enabled\":[{}],\"playing\":{},\"cursor\":{},",
            "\"transpose\":{},\"key_transpose\":{},\"octave\":{},\"seq_focus\":{},",
            "\"clock_hz\":{},\"bend_x\":{},\"bend_y\":{},\"arp\":{},\"hold\":{},",
            "\"buttons\":[{}],\"keys\":[{}],",
            "\"switches\":{{{}}},\"knobs\":{{{}}},",
            "\"params_norm\":{{{}}},\"params\":{{{}}},",
            "\"patch\":{},\"instruments\":[{}],\"sequences\":[{}],",
            "\"output\":{{\"active_voices\":{},\"master_volume\":{},\"step\":[{}],\"voices\":[{}]}},",
            "\"global\":{{\"arp_mode\":{},\"arp_octaves\":{},\"bpm\":{},\"seq_division\":{},",
            "\"midi_channel\":{},\"transposes\":[\"L\",\"M\",\"H\"]}}"
        ),
        session_id,
        ticks,
        audio_clients,
        save_status,
        step_lamps,
        state.selected,
        crate::dsp::MAX_VOICES,
        state
            .enabled
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(","),
        out.playing,
        state.sequencer.cursor,
        state.transpose,
        state.key_transpose,
        state.octave,
        state.sequencer.focus,
        fmt_f32(out.clock_hz),
        fmt_f32(state.bend_x),
        fmt_f32(state.bend_y),
        out.arp,
        out.hold,
        buttons.join(","),
        keys.join(","),
        switches.join(","),
        knobs.join(","),
        params_norm.join(","),
        params.join(","),
        state.selected + 1,
        instruments.join(","),
        sequences.join(","),
        out.active_voices(),
        fmt_f32(out.master_volume),
        out.step
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .join(","),
        voices.join(","),
        state.bank.global.arp_mode,
        state.bank.global.arp_octaves,
        fmt_f32(state.bank.global.bpm),
        state.bank.global.seq_division,
        state.bank.global.midi_channel
    );
    json.push('}');
    json
}

fn bank_json(bank: &Bank) -> String {
    let patches: Vec<String> = bank
        .patches
        .iter()
        .map(|patch| {
            let values: Vec<String> = ParamId::ALL
                .into_iter()
                .map(|param| {
                    std::format!(
                        "\"{}\":{{\"n\":{},\"v\":{}}}",
                        param.name(),
                        fmt_f32(patch.get(param)),
                        fmt_f32(patch.mapped(param))
                    )
                })
                .collect();
            std::format!("{{{}}}", values.join(","))
        })
        .collect();
    let sequences: Vec<String> = bank
        .sequences
        .iter()
        .map(|sequence| {
            let steps: Vec<String> = sequence.steps[..SEQ_STEPS]
                .iter()
                .map(|step| {
                    std::format!(
                        "{{\"n\":{},\"t\":{},\"a\":{}}}",
                        if step.is_rest() { 255 } else { step.note },
                        step.tie(),
                        step.accent()
                    )
                })
                .collect();
            std::format!(
                "{{\"length\":{},\"gate\":{},\"steps\":[{}]}}",
                sequence.loop_len(),
                fmt_f32(sequence.gate),
                steps.join(",")
            )
        })
        .collect();
    std::format!(
        "{{\"version\":1,\"patches\":[{}],\"sequences\":[{}],\"global\":{}}}",
        patches.join(","),
        sequences.join(","),
        global_json(&bank.global)
    )
}

fn global_json(global: &GlobalSettings) -> String {
    std::format!(
        "{{\"master_volume\":{},\"arp_mode\":{},\"arp_octaves\":{},\"transpose\":{},\
         \"key_transpose\":{},\"bpm\":{},\"seq_division\":{},\"midi_channel\":{}}}",
        fmt_f32(global.master_volume),
        global.arp_mode,
        global.arp_octaves,
        global.transpose,
        global.key_transpose,
        fmt_f32(global.bpm),
        global.seq_division,
        global.midi_channel
    )
}

fn parse_truthy(value: &str) -> bool {
    matches!(value, "1" | "true" | "on" | "press" | "yes")
}

/// Parse a MIDI note number or a name like `C4`, `F#2`, `Bb3`.
fn parse_note(value: &str) -> Option<u8> {
    if let Ok(note) = value.parse::<u8>() {
        return (note <= 127).then_some(note);
    }
    let mut chars = value.chars();
    let name = chars.next()?.to_ascii_uppercase();
    let mut rest: String = chars.collect();
    let mut accidental = 0i32;
    if rest.starts_with('#') {
        accidental = 1;
        rest.remove(0);
    } else if rest.starts_with('b') {
        accidental = -1;
        rest.remove(0);
    }
    let octave = rest.parse::<i32>().ok()?;
    let base = match name {
        'C' => 0,
        'D' => 2,
        'E' => 4,
        'F' => 5,
        'G' => 7,
        'A' => 9,
        'B' => 11,
        _ => return None,
    };
    let note = 12 * (octave + 1) + base + accidental;
    (0..=127).contains(&note).then_some(note as u8)
}

/// Offline demo render: the factory bank, sequencer running.
///
/// This is the exact `state -> output -> engine` path the server uses; the only
/// difference is that the samples go to a file instead of a socket.
pub fn render_demo(seconds: f32) -> std::vec::Vec<i16> {
    let mut bank = Bank::factory();
    // A faster clock makes the demo useful in a two-second file.
    bank.global.bpm = 120.0;
    let mut backend = SimInput::with_patch(&bank.patches[0]);
    backend.set_button(ButtonId::Play, true);
    let mut input = crate::input::Input::new(backend);

    let mut state = State::with_bank(bank);
    let mut output = Output::new(SimOutput::capture());
    let ticks = (seconds.max(0.05) * CONTROL_RATE) as usize;
    let samples_per_tick = (SAMPLE_RATE / CONTROL_RATE) as usize;

    for tick in 0..ticks {
        // Release PLAY after the first tick so it is an edge, not a long press.
        if tick == 2 {
            input.backend_mut().release_all_buttons();
        }
        let panel = input.update();
        state.tick(panel, 1.0 / CONTROL_RATE);
        output.apply(OutputState::derive(&state));
        output.render_frames(samples_per_tick);
    }
    output.backend_mut().take()
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn pipeline() -> (Sim, String) {
        let mut sim = Sim::new(None);
        sim.tick(0.0);
        let json = sim.snapshot_json();
        (sim, json)
    }

    #[test]
    fn control_query_drives_the_panel_and_state() {
        let (mut sim, _) = pipeline();
        sim.apply_control(
            "knob.cutoff=0.25&knob.sustain=0.5&switch.arp-enabled=on\
             &button.save=1&key.key3=1",
        );
        // Release the key so it does not stick for the next test step.
        sim.apply_control("key.key3=0");
        assert_eq!(sim.state.selected, 0);
        assert!(sim.state.panel.switches.is_on(SwitchId::ArpEnabled));
        assert!((sim.state.bank.patches[0].get(ParamId::Cutoff) - 0.25).abs() < 1e-4);
        assert!((sim.state.bank.patches[0].get(ParamId::Sustain) - 0.5).abs() < 1e-4);
    }

    #[test]
    fn malformed_control_queries_are_ignored() {
        let (mut sim, _) = pipeline();
        sim.apply_control(
            "knob.attack=not-a-number&garbage&=&button.nope=1&knob.nope=0.5\
             &switch.nope=on&seq.9.9=60&instrument=99&page=999",
        );
        assert_eq!(sim.state.selected, 0);
    }

    #[test]
    fn the_snapshot_contains_every_documented_field() {
        let (sim, json) = pipeline();
        for expected in [
            "\"mode\":\"sim\"",
            "\"audio_clients\":",
            "\"save_status\":\"\"",
            "\"step_lamps\":[70,70,30,",
            "\"selected\":0",
            "\"enabled\":[",
            "\"buttons\":[",
            "\"keys\":[",
            "\"switches\":{",
            "\"knobs\":{",
            "\"params_norm\":{",
            "\"params\":{",
            "\"instruments\":[",
            "\"sequences\":[",
            "\"output\":{",
            "\"active_voices\":0",
            "\"patch\":1",
        ] {
            assert!(json.contains(expected), "missing {expected} in {json}");
        }
        assert_eq!(sim.state.selected, 0);
    }

    #[test]
    fn snapshot_session_id_is_stable_until_the_simulator_restarts() {
        let (mut sim, json) = pipeline();
        let session = std::format!("\"session_id\":\"{:016x}\"", sim.session_id);
        assert!(json.contains(&session));
        sim.apply_control("seq.1.gate=0.75");
        assert!(sim.snapshot_json().contains(&session));
        let (restarted, json) = pipeline();
        assert_ne!(sim.session_id, restarted.session_id);
        assert!(!json.contains(&session));
    }

    #[test]
    fn the_inventory_covers_all_sections_and_keys() {
        let json = inventory_json();
        for expected in [
            "\"name\":\"vco\"",
            "\"name\":\"mixer\"",
            "\"name\":\"vcf\"",
            "\"name\":\"env\"",
            "\"name\":\"lfo\"",
            "\"name\":\"controller\"",
            "\"name\":\"performance\"",
            "\"name\":\"instrument\"",
            "\"kind\":\"param\",\"name\":\"cutoff\"",
            "\"kind\":\"param\",\"name\":\"vco-range\"",
            "\"kind\":\"switch\",\"name\":\"arp-enabled\"",
            "\"kind\":\"step\",\"name\":\"seq-1-1\",\"step\":0",
            "\"kind\":\"button\",\"name\":\"play\"",
            "\"kind\":\"bend\",\"name\":\"bend-x\"",
            "\"name\":\"key0\",\"label\":\"F2\",\"black\":false,\"midi\":41",
            "\"name\":\"key31\",\"label\":\"C5\",\"black\":false,\"midi\":72",
            "\"sequencer\":{\"steps\":16,\"page_steps\":16",
        ] {
            assert!(json.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn sequence_editing_by_wire_name_works() {
        let (mut sim, _) = pipeline();
        sim.apply_control("seq.1.0=C2&seq.1.1=rest&seq.1.2=48&seq.1.length=8&seq.1.gate=0.75");
        let seq = sim.state.bank.sequences[0];
        assert_eq!(seq.get(0).note, 36);
        assert!(seq.get(1).is_rest());
        assert_eq!(seq.get(2).note, 48);
        assert_eq!(seq.length, 8);
        assert!((seq.gate - 0.75).abs() < 1e-6);
    }

    #[test]
    fn note_names_parse_with_accidentals() {
        assert_eq!(parse_note("C4"), Some(60));
        assert_eq!(parse_note("c4"), Some(60));
        assert_eq!(parse_note("F#2"), Some(42));
        assert_eq!(parse_note("Bb3"), Some(58));
        assert_eq!(parse_note("127"), Some(127));
        assert_eq!(parse_note("128"), None);
        assert_eq!(parse_note("H2"), None);
    }

    fn temporary_bank_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(std::format!(
            "pacopi-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn save_and_load_persist_to_a_temporary_bank() {
        let dir = temporary_bank_dir();
        let path = dir.join("test.bank");
        let mut sim = Sim::new(Some(path.clone()));
        sim.apply_control("knob.cutoff=0.5&save=1");
        assert!(path.exists(), "bank file was not written");
        sim.apply_control("knob.cutoff=0.125&save=1");

        let loaded = Sim::new(Some(path));
        assert_eq!(loaded.state.bank.patches[0].get(ParamId::Cutoff), 0.125);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_after_failed_save_restores_the_last_successful_save() {
        let dir = temporary_bank_dir();
        let path = dir.join("test.bank");
        let mut sim = Sim::new(Some(path.clone()));
        sim.apply_control("knob.cutoff=0.5&master=0.25&save=1");
        assert!(path.exists(), "bank file was not written");
        assert!(sim.snapshot_json().contains("\"save_status\":\"SAVED\""));
        let saved = sim.state.bank;

        // Replacing a directory with the temporary bank file must fail.
        std::fs::rename(&path, dir.join("previous.bank")).unwrap();
        std::fs::create_dir(&path).unwrap();
        sim.apply_control("knob.cutoff=0.125&master=0.75");
        let edited = sim.state.bank;
        assert_ne!(edited, saved);
        sim.apply_control("save=1");
        assert_eq!(sim.state.bank, edited);
        assert!(
            sim.snapshot_json()
                .contains("\"save_status\":\"SAVE FAILED\"")
        );

        sim.apply_control("load=1");
        assert_eq!(sim.state.bank, saved);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn load_restores_the_virtual_global_knobs_on_the_press_edge() {
        let (mut sim, _) = pipeline();
        sim.apply_control("master=0.3&knob.bpm=0.62&save=1");
        let saved = sim.state.saved.global;
        sim.apply_control("master=0.9&knob.bpm=0.2");
        assert_ne!(sim.state.bank.global, saved);

        sim.apply_control("button.load=1");
        assert_eq!(sim.state.bank.global, saved);
        assert_eq!(sim.output.state().master_volume, saved.master_volume);
        assert_eq!(sim.panel().knobs.normalized(KnobId::Master), 0.3);
        assert_eq!(sim.panel().knobs.normalized(KnobId::Bpm), 0.62);

        // Holding LOAD doesn't continually undo edits.
        sim.apply_control("master=0.5");
        assert_eq!(sim.state.bank.global.master_volume, 0.5);
        sim.apply_control("button.load=0");
        sim.apply_control("load=1");
        sim.tick(1.0 / CONTROL_RATE);
        assert_eq!(sim.state.bank.global, saved);
    }

    #[test]
    fn small_virtual_pot_edits_take_effect_after_load() {
        let (mut sim, _) = pipeline();
        sim.apply_control("knob.cutoff=0.5&save=1");
        sim.apply_control("knob.cutoff=0.75");
        sim.apply_control("load=1");
        assert_eq!(sim.state.patch().get(ParamId::Cutoff), 0.5);

        sim.apply_control("knob.cutoff=0.501");
        assert_eq!(sim.state.patch().get(ParamId::Cutoff), 0.501);
    }

    #[test]
    fn panic_releases_the_held_arp_chord_without_flipping_switches() {
        let (mut sim, _) = pipeline();
        sim.apply_control("switch.hold=on&switch.arp-enabled=on&key.key3=1");
        sim.apply_control("key.key3=0");
        sim.tick(0.2);
        assert!(sim.state.arp.gate_ticks > 0);
        assert_eq!(sim.output.state().active_voices(), 1);

        sim.apply_control("panic=1");
        sim.tick(0.2);
        assert!(sim.state.keys.is_empty());
        assert_eq!(sim.state.arp.gate_ticks, 0);
        assert_eq!(sim.output.state().active_voices(), 0);
        assert!(sim.output.state().arp && sim.output.state().hold);
    }

    #[test]
    fn the_offline_render_is_audible_and_bounded() {
        let samples = render_demo(1.0);
        assert_eq!(samples.len(), (1.0 * SAMPLE_RATE) as usize);
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 100, "peak {peak}");
        let nonzero = samples.iter().filter(|s| **s != 0).count();
        assert!(nonzero > samples.len() / 4, "too much silence: {nonzero}");
    }

    #[test]
    fn audio_ring_broadcasts_without_consuming_other_clients_samples() {
        let ring = AudioRing::new(4);
        let mut fast = ring.subscribe();
        let mut slow = ring.subscribe();
        ring.push_codes(&[2049, 2050, 2051]);

        let mut out = [0; 4];
        assert_eq!(ring.read(&mut fast, &mut out[..2], Duration::ZERO), 2);
        assert_eq!(&out[..2], &[16, 32]);
        assert_eq!(ring.read(&mut slow, &mut out, Duration::ZERO), 3);
        assert_eq!(&out[..3], &[16, 32, 48]);
        assert_eq!(ring.read(&mut fast, &mut out, Duration::ZERO), 1);
        assert_eq!(out[0], 48);
    }

    #[test]
    fn audio_ring_skips_overwritten_samples_and_new_clients_start_live() {
        let ring = AudioRing::new(4);
        let mut slow = ring.subscribe();
        ring.push_codes(&[2049, 2050, 2051, 2052, 2053, 2054]);
        let mut new = ring.subscribe();
        let mut out = [0; 4];
        assert_eq!(ring.read(&mut new, &mut out, Duration::ZERO), 0);
        assert_eq!(ring.read(&mut slow, &mut out, Duration::ZERO), 4);
        assert_eq!(out, [48, 64, 80, 96]);

        ring.push_codes(&[2055]);
        for cursor in [&mut slow, &mut new] {
            assert_eq!(ring.read(cursor, &mut out, Duration::ZERO), 1);
            assert_eq!(out[0], 112);
        }
    }

    fn http_connection() -> (TcpStream, std::thread::JoinHandle<io::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        let worker = std::thread::spawn(move || {
            handle_conn(
                server,
                Arc::new(Mutex::new(Sim::new(None))),
                Arc::new(AudioRing::new(RING_SAMPLES)),
                Arc::new(AtomicUsize::new(0)),
            )
        });
        (client, worker)
    }

    #[test]
    fn http_waits_for_complete_headers_even_across_tcp_reads() {
        let (mut client, worker) = http_connection();
        client
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        client
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r")
            .unwrap();
        let err = client.read(&mut [0]).unwrap_err();
        assert!(matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));

        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        client.write_all(b"\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        worker.join().unwrap().unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with("\r\n\r\nok\n"));
    }

    #[test]
    fn http_rejects_oversized_incomplete_and_stalled_headers() {
        let oversized = [b'a'; MAX_HEADER_BYTES];
        let incomplete = b"GET /control?master=0 HTTP/1.1\r\n";
        for (request, close_write, status) in [
            (&oversized[..], true, "431"),
            (&incomplete[..], true, "400"),
            (&incomplete[..], false, "408"),
        ] {
            let (mut client, worker) = http_connection();
            client.write_all(request).unwrap();
            if close_write {
                client.shutdown(std::net::Shutdown::Write).unwrap();
            }
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            worker.join().unwrap().unwrap();
            assert!(
                response.starts_with(&std::format!("HTTP/1.1 {status} ")),
                "{response}"
            );
        }
    }

    #[test]
    fn bank_json_is_parseable_shape() {
        let json = bank_json(&Bank::factory());
        assert!(json.starts_with("{\"version\":1"));
        assert!(json.contains("\"patches\":["));
        assert!(json.contains("\"sequences\":["));
        assert!(json.contains("\"global\":{"));
    }
}
