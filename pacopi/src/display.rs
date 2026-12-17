//! SSD1306 128x64 I²C status display.
//!
//! The display at 0x3C shares I²C0 with the two TLC59116s. It shows the
//! performance values a player cannot infer from a slider's position: BPM,
//! master volume, cutoff, resonance, VCO tune, pulse width and LFO rate. The
//! bottom line shows temporary control and save feedback. The frame is sampled
//! at 5 Hz; changed frames are sent in FIFO-sized chunks.
//!
//! The driver only writes; the SSD1306 is never read back. The RAM layout is
//! 8 pages of 128 bytes, bit 0 of each byte at the top of the page.
//!
//! The module's four pins are 1 VCC, 2 GND, 3 SCL, 4 SDA (VCC first); the board
//! ties `DS1` pad 1 to +3V3 and pad 2 to GND. Nothing here depends on the pin
//! order — the bus is I²C — but the docs and the fab silk do.

use crate::output::OutputState;
use crate::panel_i2c::{Delay, FIFO_DEPTH, PanelClient, PanelWrite};
use crate::params::ParamId;
use crate::state::{PanelNotice, State};

pub(crate) const ADDR: u8 = 0x3C;
const WIDTH: usize = 128;
const HEIGHT: usize = 64;
const PAGES: usize = HEIGHT / 8;
const FRAME_LEN: usize = WIDTH * PAGES;
const CHUNK_LEN: usize = FIFO_DEPTH - 1; // one byte for the 0x40 prefix
const RETRY_US: u32 = 100_000;
const WINDOW: &[u8] = &[0x00, 0x21, 0, WIDTH as u8 - 1, 0x22, 0, PAGES as u8 - 1];

/// SSD1306 initialisation, with the 0x00 command-stream control byte first.
const INIT: &[u8] = &[
    0x00, // command stream
    0xAE, // display off
    0xD5, 0x80, // clock divide
    0xA8, 0x3F, // multiplex 1/64
    0xD3, 0x00, // display offset
    0x40, // start line 0
    0x8D, 0x14, // charge pump on
    0x20, 0x00, // horizontal addressing
    0xA1, // segment remap
    0xC8, // COM scan dec
    0xDA, 0x12, // COM pins
    0x81, 0xCF, // contrast
    0xD9, 0xF1, // pre-charge
    0xDB, 0x40, // VCOMH
    0xA4, // display follows RAM
    0xA6, // normal (not inverted)
    0xAF, // display on
];

#[derive(Clone, Copy)]
enum DisplayPhase {
    Init,
    Window,
    Data(usize),
    Idle,
}

pub(crate) struct Ssd1306 {
    frame: Frame,
    phase: DisplayPhase,
    delay: Delay,
}

impl Ssd1306 {
    pub(crate) const fn new() -> Self {
        Self {
            frame: Frame([0; FRAME_LEN]),
            phase: DisplayPhase::Init,
            delay: Delay::new(),
        }
    }

    /// Leave a frame unchanged once its data writes have started.
    pub(crate) fn sample(&mut self, state: &State, out: &OutputState) -> bool {
        if matches!(self.phase, DisplayPhase::Data(_)) {
            return false;
        }
        let frame = Frame::render(state.bank.global.bpm, out, state.panel_notice());
        if self.frame.0 != frame.0 {
            self.frame = frame;
            if matches!(self.phase, DisplayPhase::Idle) {
                self.phase = DisplayPhase::Window;
            }
        }
        true
    }

    pub(crate) fn next_write(&mut self, now: u32) -> Option<PanelWrite> {
        if !self.delay.ready(now) {
            return None;
        }
        let client = PanelClient::Display;
        match self.phase {
            DisplayPhase::Init => Some(PanelWrite::new(client, INIT, &[])),
            DisplayPhase::Window => Some(PanelWrite::new(client, WINDOW, &[])),
            // In horizontal addressing mode the column/page pointer carries
            // over between writes, including chunks crossing a page boundary.
            DisplayPhase::Data(offset) => Some(PanelWrite::new(
                client,
                &[0x40],
                &self.frame.0[offset..(offset + CHUNK_LEN).min(FRAME_LEN)],
            )),
            DisplayPhase::Idle => None,
        }
    }

    pub(crate) fn complete(&mut self, now: u32, write: &PanelWrite, ok: bool) {
        if !ok {
            // A partial write may have advanced the RAM pointer by an unknown
            // amount, or the display may have reset. Re-init and resend the
            // window and whole frame rather than retrying the same chunk.
            self.phase = DisplayPhase::Init;
            self.delay.wait(now, RETRY_US);
            return;
        }
        self.phase = match self.phase {
            DisplayPhase::Init => DisplayPhase::Window,
            DisplayPhase::Window => DisplayPhase::Data(0),
            DisplayPhase::Data(offset) => {
                let next = offset + write.bytes().len() - 1;
                if next == FRAME_LEN {
                    DisplayPhase::Idle
                } else {
                    DisplayPhase::Data(next)
                }
            }
            DisplayPhase::Idle => unreachable!(),
        };
    }
}

struct Frame([u8; FRAME_LEN]);

impl Frame {
    fn render(bpm: f32, out: &OutputState, notice: Option<PanelNotice>) -> Self {
        let mut frame = Self([0; FRAME_LEN]);
        let bpm = bpm.max(0.0) as u32;
        let master = (out.master_volume * 100.0).clamp(0.0, 100.0) as u32;
        let cutoff = out.patch.mapped(ParamId::Cutoff);
        let resonance = (out.patch.mapped(ParamId::Resonance) * 100.0).clamp(0.0, 100.0) as u32;
        let tune = out.patch.mapped(ParamId::VcoTune) as i32;
        let pulse = (out.patch.mapped(ParamId::PulseWidth) * 100.0).clamp(0.0, 100.0) as u32;
        let lfo = out.patch.mapped(ParamId::LfoRate).max(0.0);

        let mut value = [0u8; 10];
        let (line, len) = line_with_u32("BPM", bpm, &mut value);
        frame.draw_line(0, 0, &line[..len]);
        let (line, len) = line_with_percent("MASTER", master, &mut value);
        frame.draw_line(0, 8, &line[..len]);
        let (line, len) = line_with_cutoff("CUTOFF", cutoff, &mut value);
        frame.draw_line(0, 16, &line[..len]);
        let (line, len) = line_with_percent("RES", resonance, &mut value);
        frame.draw_line(0, 24, &line[..len]);
        let (line, len) = line_with_tune("TUNE", tune, &mut value);
        frame.draw_line(0, 32, &line[..len]);
        let (line, len) = line_with_percent("PW", pulse, &mut value);
        frame.draw_line(0, 40, &line[..len]);
        let (line, len) = line_with_lfo("LFO", lfo, &mut value);
        frame.draw_line(0, 48, &line[..len]);
        if let Some(notice) = notice {
            frame.draw_notice(notice, &mut value);
        }
        frame
    }

    fn draw_notice(&mut self, notice: PanelNotice, value: &mut [u8; 10]) {
        let line;
        let len;
        let text: &[u8] = match notice {
            PanelNotice::ArpMode(mode) => match mode {
                1 => b"ARP MODE DOWN",
                2 => b"ARP MODE UP/DOWN",
                3 => b"ARP MODE RANDOM",
                _ => b"ARP MODE UP",
            },
            PanelNotice::ArpOctaves(octaves) => {
                (line, len) = line_with_u32("ARP OCTAVES", u32::from(octaves), value);
                &line[..len]
            }
            PanelNotice::KeyTranspose(semitones) => {
                (line, len) = line_with_signed("KEY TRANSPOSE", i32::from(semitones), value);
                &line[..len]
            }
            PanelNotice::Saving => b"SAVING",
            PanelNotice::Saved => b"SAVED",
            PanelNotice::SaveFailed => b"SAVE FAILED",
        };
        self.draw_line(0, 56, text);
    }

    fn draw_line(&mut self, x: usize, y: usize, text: &[u8]) {
        let mut cx = x;
        for &ch in text {
            let glyph = glyph(ch);
            for (col, bits) in glyph.iter().enumerate() {
                for row in 0..7 {
                    if bits & (1 << row) != 0 {
                        self.pixel(cx + col, y + row);
                    }
                }
            }
            cx += 6;
            if cx >= WIDTH {
                break;
            }
        }
    }

    fn pixel(&mut self, x: usize, y: usize) {
        if x < WIDTH && y < HEIGHT {
            self.0[(y / 8) * WIDTH + x] |= 1 << (y % 8);
        }
    }
}

fn line_start(label: &[u8]) -> ([u8; 21], usize) {
    let mut line = [b' '; 21];
    let mut len = 0;
    for &b in label {
        line[len] = b;
        len += 1;
    }
    while len < 6 {
        line[len] = b' ';
        len += 1;
    }
    line[len] = b' ';
    len += 1;
    (line, len)
}

fn push_u32(buf: &mut [u8], mut n: u32) -> usize {
    let mut tmp = [0u8; 10];
    let mut len = 0;
    if n == 0 {
        tmp[0] = b'0';
        len = 1;
    } else {
        while n > 0 {
            tmp[len] = b'0' + (n % 10) as u8;
            n /= 10;
            len += 1;
        }
    }
    for i in 0..len {
        buf[i] = tmp[len - 1 - i];
    }
    len
}

fn line_with_u32(label: &str, value: u32, buf: &mut [u8; 10]) -> ([u8; 21], usize) {
    let (mut line, mut len) = line_start(label.as_bytes());
    let n = push_u32(buf, value);
    line[len..len + n].copy_from_slice(&buf[..n]);
    len += n;
    (line, len)
}

fn line_with_percent(label: &str, value: u32, buf: &mut [u8; 10]) -> ([u8; 21], usize) {
    let (line, len) = line_with_u32(label, value, buf);
    let mut out = line;
    out[len] = b'%';
    (out, len + 1)
}

fn line_with_cutoff(label: &str, hz: f32, buf: &mut [u8; 10]) -> ([u8; 21], usize) {
    let (mut line, mut len) = line_start(label.as_bytes());
    let n = if hz >= 1000.0 {
        let whole = (hz / 1000.0) as u32;
        let frac = ((hz % 1000.0) / 100.0) as u32;
        let a = push_u32(&mut buf[0..], whole);
        line[len..len + a].copy_from_slice(&buf[..a]);
        len += a;
        line[len] = b'.';
        len += 1;
        line[len] = b'0' + frac as u8;
        len += 1;
        line[len] = b'K';
        len + 1
    } else {
        let a = push_u32(&mut buf[0..], hz.max(0.0) as u32);
        line[len..len + a].copy_from_slice(&buf[..a]);
        len += a;
        line[len] = b'H';
        len + 1
    };
    (line, n)
}

fn line_with_signed(label: &str, value: i32, buf: &mut [u8; 10]) -> ([u8; 21], usize) {
    let (mut line, mut len) = line_start(label.as_bytes());
    line[len] = if value >= 0 { b'+' } else { b'-' };
    len += 1;
    let a = push_u32(buf, value.unsigned_abs());
    line[len..len + a].copy_from_slice(&buf[..a]);
    (line, len + a)
}

fn line_with_tune(label: &str, cents: i32, buf: &mut [u8; 10]) -> ([u8; 21], usize) {
    let (mut line, len) = line_with_signed(label, cents, buf);
    line[len] = b'C';
    (line, len + 1)
}

fn line_with_lfo(label: &str, hz: f32, buf: &mut [u8; 10]) -> ([u8; 21], usize) {
    let (mut line, mut len) = line_start(label.as_bytes());
    let tenths = (hz * 10.0).max(0.0) as u32;
    let a = push_u32(buf, tenths / 10);
    line[len..len + a].copy_from_slice(&buf[..a]);
    len += a;
    line[len] = b'.';
    len += 1;
    line[len] = b'0' + (tenths % 10) as u8;
    len += 1;
    line[len] = b'H';
    (line, len + 1)
}

/// 5x7 column font, LSB at the top. Unsupported characters are drawn as spaces.
fn glyph(ch: u8) -> [u8; 5] {
    match ch {
        b'0' => [0x3E, 0x51, 0x49, 0x45, 0x3E],
        b'1' => [0x00, 0x42, 0x7F, 0x40, 0x00],
        b'2' => [0x42, 0x61, 0x51, 0x49, 0x46],
        b'3' => [0x21, 0x41, 0x45, 0x4B, 0x31],
        b'4' => [0x18, 0x14, 0x12, 0x7F, 0x10],
        b'5' => [0x27, 0x45, 0x45, 0x45, 0x39],
        b'6' => [0x3C, 0x4A, 0x49, 0x49, 0x30],
        b'7' => [0x01, 0x71, 0x09, 0x05, 0x03],
        b'8' => [0x36, 0x49, 0x49, 0x49, 0x36],
        b'9' => [0x06, 0x49, 0x49, 0x29, 0x1E],
        b'A' => [0x7E, 0x11, 0x11, 0x11, 0x7E],
        b'B' => [0x7F, 0x49, 0x49, 0x49, 0x36],
        b'C' => [0x3E, 0x41, 0x41, 0x41, 0x22],
        b'D' => [0x7F, 0x41, 0x41, 0x22, 0x1C],
        b'E' => [0x7F, 0x49, 0x49, 0x49, 0x41],
        b'F' => [0x7F, 0x09, 0x09, 0x09, 0x01],
        b'G' => [0x3E, 0x41, 0x49, 0x49, 0x7A],
        b'H' => [0x7F, 0x08, 0x08, 0x08, 0x7F],
        b'I' => [0x00, 0x41, 0x7F, 0x41, 0x00],
        b'J' => [0x20, 0x40, 0x41, 0x3F, 0x01],
        b'K' => [0x7F, 0x08, 0x14, 0x22, 0x41],
        b'L' => [0x7F, 0x40, 0x40, 0x40, 0x40],
        b'M' => [0x7F, 0x02, 0x0C, 0x02, 0x7F],
        b'N' => [0x7F, 0x04, 0x08, 0x10, 0x7F],
        b'O' => [0x3E, 0x41, 0x41, 0x41, 0x3E],
        b'P' => [0x7F, 0x09, 0x09, 0x09, 0x06],
        b'Q' => [0x3E, 0x41, 0x51, 0x21, 0x5E],
        b'R' => [0x7F, 0x09, 0x19, 0x29, 0x46],
        b'S' => [0x46, 0x49, 0x49, 0x49, 0x31],
        b'T' => [0x01, 0x01, 0x7F, 0x01, 0x01],
        b'U' => [0x3F, 0x40, 0x40, 0x40, 0x3F],
        b'V' => [0x1F, 0x20, 0x40, 0x20, 0x1F],
        b'W' => [0x3F, 0x40, 0x38, 0x40, 0x3F],
        b'X' => [0x63, 0x14, 0x08, 0x14, 0x63],
        b'Y' => [0x07, 0x08, 0x70, 0x08, 0x07],
        b'Z' => [0x61, 0x51, 0x49, 0x45, 0x43],
        b'%' => [0x62, 0x64, 0x08, 0x13, 0x23],
        b'+' => [0x08, 0x08, 0x3E, 0x08, 0x08],
        b'-' => [0x08, 0x08, 0x08, 0x08, 0x08],
        b'.' => [0x00, 0x60, 0x60, 0x00, 0x00],
        b'/' => [0x20, 0x10, 0x08, 0x04, 0x02],
        _ => [0; 5],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyphs_have_five_columns() {
        for ch in b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ%+-. " {
            assert_eq!(glyph(*ch).len(), 5);
        }
    }

    #[test]
    fn panel_notices_render_only_on_the_last_line() {
        let out = OutputState::default();
        let baseline = Frame::render(120.0, &out, None);
        let last_page = 7 * WIDTH;
        assert_eq!(baseline.0[last_page..], [0; WIDTH]);

        let cases: [(PanelNotice, &[u8]); 10] = [
            (PanelNotice::ArpMode(0), b"ARP MODE UP"),
            (PanelNotice::ArpMode(1), b"ARP MODE DOWN"),
            (PanelNotice::ArpMode(2), b"ARP MODE UP/DOWN"),
            (PanelNotice::ArpMode(3), b"ARP MODE RANDOM"),
            (PanelNotice::ArpOctaves(4), b"ARP OCTAVES 4"),
            (PanelNotice::KeyTranspose(11), b"KEY TRANSPOSE +11"),
            (PanelNotice::KeyTranspose(-12), b"KEY TRANSPOSE -12"),
            (PanelNotice::Saving, b"SAVING"),
            (PanelNotice::Saved, b"SAVED"),
            (PanelNotice::SaveFailed, b"SAVE FAILED"),
        ];
        for (notice, text) in cases {
            assert!(text.len() * 6 <= WIDTH);
            assert!(text.iter().all(|&ch| ch == b' ' || glyph(ch) != [0; 5]));
            let mut expected = Frame([0; FRAME_LEN]);
            expected.draw_line(0, 0, text);
            let frame = Frame::render(120.0, &out, Some(notice));
            assert_eq!(frame.0[..last_page], baseline.0[..last_page]);
            assert_eq!(frame.0[last_page..], expected.0[..WIDTH]);
        }
    }

    #[test]
    fn panel_oled_chunks_cover_ram_and_retry_from_the_start() {
        let mut display = Ssd1306::new();
        display.frame.0 = core::array::from_fn(|i| i as u8);
        let init = display.next_write(0).unwrap();
        assert_eq!(init.bytes(), INIT);
        display.complete(1, &init, true);
        let window = display.next_write(1).unwrap();
        assert_eq!(window.bytes(), &[0x00, 0x21, 0, 127, 0x22, 0, 7]);
        display.complete(2, &window, true);
        let chunk = display.next_write(2).unwrap();
        display.complete(3, &chunk, false);
        assert!(display.next_write(3 + RETRY_US - 1).is_none());
        let now = 3 + RETRY_US;
        for expected in [INIT, WINDOW] {
            let write = display.next_write(now).unwrap();
            assert_eq!(write.bytes(), expected);
            display.complete(now, &write, true);
        }
        let frame = display.frame.0;
        for expected in frame.chunks(CHUNK_LEN) {
            let write = display.next_write(now).unwrap();
            assert_eq!(write.bytes()[0], 0x40);
            assert_eq!(&write.bytes()[1..], expected);
            display.complete(now, &write, true);
        }
        assert!(display.next_write(now).is_none());
    }

    #[test]
    fn u32_number_writes_in_order() {
        let mut buf = [0u8; 10];
        let n = push_u32(&mut buf, 120);
        assert_eq!(&buf[..n], b"120");
    }
}
