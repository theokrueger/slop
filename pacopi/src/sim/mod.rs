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
//! | `GET /state` | JSON: every control, the patch/sequence, output |
//! | `GET /control?...` | drive the panel; returns the refreshed snapshot |
//! | `GET /audio.wav` | chunked 48 kHz mono PCM from the shared engine |
//! | `GET /bank` | download the 1280-byte instrument bank |
//! | `GET /bank.json` | the bank as human-readable JSON |
//!
//! Threads: one audio thread renders blocks into a bounded ring, one control
//! thread ticks at 1 kHz, and the accept loop spawns a short-lived thread per
//! connection. No async runtime, no `serde`, no extra crates.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::string::{String, ToString};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use std::vec::Vec;

use crate::bank::{Bank, GlobalSettings};
use crate::dsp::{SAMPLE_RATE, dac_to_i16};
use crate::input::{
    ButtonId, ControlGroup, KEY_COUNT, KnobId, PanelState, SEQUENCER_MEASURES, SEQUENCER_STEPS,
    STEP_BUTTONS, SwitchId, SwitchPosition, key_is_black, key_name, sim_input::SimInput,
};
use crate::output::{Output, OutputState, sim_output::SimOutput};
use crate::params::ParamId;
use crate::sequence::SEQ_STEPS;
use crate::state::{CONTROL_RATE, State};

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

const READ_TIMEOUT: Duration = Duration::from_millis(500);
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

    for stream in listener.incoming() {
        let stream = stream?;
        let sim = Arc::clone(&sim);
        let ring = Arc::clone(&ring);
        let clients = Arc::clone(&clients);
        std::thread::spawn(move || {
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

/// The live instrument.
struct Sim {
    input: crate::input::Input<SimInput>,
    state: State,
    output: Output<SimOutput>,
    bank_path: Option<PathBuf>,
    load_note: String,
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
        let mut input = crate::input::Input::new(SimInput::with_patch(&bank.patches[0]));
        input
            .backend_mut()
            .set_knob(KnobId::Master, bank.global.master_volume);
        input.backend_mut().set_knob(
            KnobId::Bpm,
            (bank.global.bpm - crate::bank::BPM_MIN)
                / (crate::bank::BPM_MAX - crate::bank::BPM_MIN),
        );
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
            ticks: 0,
            synced_epoch: 0,
            clients: None,
        }
    }

    /// One control tick. `dt = 0` processes edges without advancing time.
    fn tick(&mut self, dt: f32) {
        let panel = self.input.update();
        self.state.tick(panel, dt);

        self.sync_epoch_now();

        if self.state.save_requested {
            self.state.save_requested = false;
            self.persist();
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

    fn persist(&mut self) {
        let Some(path) = &self.bank_path else {
            return;
        };
        let bytes = self.state.bank.to_bytes();
        let tmp = path.with_extension("bank.tmp");
        let result = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path));
        match result {
            Ok(()) => std::println!("sim: saved {} ({} bytes)", path.display(), bytes.len()),
            Err(err) => std::eprintln!("sim: could not save {}: {err}", path.display()),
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
                if let Ok(v) = value.parse::<f32>() {
                    self.input
                        .backend_mut()
                        .set_knob(KnobId::Master, v.clamp(0.0, 1.0));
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
                {
                    self.input.backend_mut().set_knob(knob, position);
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
                    self.state.bank.sequences[track].clear();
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
            self.ticks,
            clients,
        )
    }
}

/// Load a bank, falling back to the factory image.
fn load_bank(path: Option<&std::path::Path>) -> (Bank, String) {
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

/// Bounded PCM ring shared by the audio thread and WAV clients.
struct AudioRing {
    buffer: Mutex<VecDeque<i16>>,
    ready: Condvar,
    capacity: usize,
}

impl AudioRing {
    fn new(capacity: usize) -> Self {
        Self {
            buffer: Mutex::new(VecDeque::with_capacity(capacity)),
            ready: Condvar::new(),
            capacity,
        }
    }

    fn clear(&self) {
        self.buffer.lock().unwrap().clear();
    }

    fn push_codes(&self, codes: &[u16]) {
        let mut buffer = self.buffer.lock().unwrap();
        for code in codes {
            if buffer.len() >= self.capacity {
                buffer.pop_front();
            }
            buffer.push_back(dac_to_i16(*code));
        }
        self.ready.notify_all();
    }

    /// Pop up to `max` samples, waiting up to `timeout` for the first one.
    fn pop(&self, out: &mut Vec<i16>, max: usize, timeout: Duration) -> bool {
        out.clear();
        let mut buffer = self.buffer.lock().unwrap();
        if buffer.is_empty() {
            let (next, _) = self
                .ready
                .wait_timeout(buffer, timeout)
                .unwrap_or_else(|e| e.into_inner());
            buffer = next;
        }
        while out.len() < max {
            match buffer.pop_front() {
                Some(sample) => out.push(sample),
                None => break,
            }
        }
        !out.is_empty()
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

/// One request per connection; `Connection: close` keeps bookkeeping trivial.
fn handle_conn(
    mut stream: TcpStream,
    sim: Arc<Mutex<Sim>>,
    ring: Arc<AudioRing>,
    clients: Arc<AtomicUsize>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut buf = [0u8; 4096];
    let read = stream.read(&mut buf)?;
    if read == 0 {
        return Ok(());
    }
    let request = String::from_utf8_lossy(&buf[..read]);
    let line = request.lines().next().unwrap_or_default();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or("/");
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
    let first = clients.fetch_add(1, Ordering::SeqCst) == 0;
    if first {
        ring.clear();
    }

    let result = (|| -> io::Result<()> {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\n\
             Content-Type: audio/wav\r\n\
             Cache-Control: no-store\r\n\
             Transfer-Encoding: chunked\r\n\
             Connection: close\r\n\r\n"
        )?;
        // The WAV header is body bytes, so it must be a chunk too.
        let header = crate::output::sim_output::wav_header(SAMPLE_RATE as u32, None);
        write!(stream, "{:X}\r\n", header.len())?;
        stream.write_all(&header)?;
        stream.write_all(b"\r\n")?;

        let mut pcm = Vec::with_capacity(512);
        let mut bytes = Vec::with_capacity(1024);
        loop {
            if !ring.pop(&mut pcm, 512, Duration::from_millis(150)) {
                continue;
            }
            bytes.clear();
            for sample in &pcm {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
            write!(stream, "{:X}\r\n", bytes.len())?;
            stream.write_all(&bytes)?;
            stream.write_all(b"\r\n")?;
        }
    })();
    clients.fetch_sub(1, Ordering::SeqCst);
    result
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn respond_download(stream: &mut TcpStream, name: &str, body: &[u8]) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {OCTET}\r\n\
         Content-Length: {}\r\n\
         Content-Disposition: attachment; filename=\"{name}\"\r\n\
         Connection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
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

    let _ = write!(
        json,
        concat!(
            "{{\"mode\":\"sim\",\"ticks\":{},\"audio_clients\":{},",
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
        ticks,
        audio_clients,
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
    use std::vec::Vec;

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

    #[test]
    fn save_and_load_persist_to_a_temporary_bank() {
        let path = std::env::temp_dir().join(std::format!(
            "pacopi-test-{}-{}.bank",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let mut sim = Sim::new(Some(path.clone()));
        sim.tick(0.0);
        sim.state.bank.patches[0].set(ParamId::Cutoff, 0.125);
        sim.state.save_requested = true;
        sim.tick(0.001);
        assert!(path.exists(), "bank file was not written");

        let mut loaded = Sim::new(Some(path.clone()));
        loaded.tick(0.0);
        assert_eq!(loaded.state.bank.patches[0].get(ParamId::Cutoff), 0.125);
        let _ = std::fs::remove_file(path);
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
    fn audio_ring_drops_old_samples_when_full() {
        let ring = AudioRing::new(4);
        ring.push_codes(&[0, 1, 2, 3, 4, 5]);
        let mut out = Vec::new();
        assert!(ring.pop(&mut out, 10, Duration::from_millis(0)));
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], dac_to_i16(2));
        assert_eq!(out[3], dac_to_i16(5));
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
