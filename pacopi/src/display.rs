//! SSD1306 128x64 I²C status display.
//!
//! The display shares I²C0 with the two TLC59116s at 0x3C. It shows the
//! performance values a player cannot infer from a slider's position: BPM,
//! master volume, cutoff, resonance, VCO tune, pulse width and LFO rate. The
//! frame is rebuilt at 5 Hz, which is plenty for text and keeps the control
//! loop's I²C budget small.
//!
//! The driver only writes; the SSD1306 is never read back. The RAM layout is
//! 8 pages of 128 bytes, bit 0 of each byte at the top of the page.
//!
//! The module's four pins are 1 VCC, 2 GND, 3 SCL, 4 SDA (VCC first); the board
//! ties `DS1` pad 1 to +3V3 and pad 2 to GND. Nothing here depends on the pin
//! order — the bus is I²C — but the docs and the fab silk do.

use embedded_hal::i2c::I2c;

use crate::leds::LedI2c;
use crate::output::OutputState;
use crate::params::ParamId;
use crate::state::State;

const ADDR: u8 = 0x3C;
const WIDTH: usize = 128;
const HEIGHT: usize = 64;
const PAGES: usize = HEIGHT / 8;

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

pub struct Ssd1306 {
    frame: [u8; WIDTH * PAGES],
    initialised: bool,
}

impl Default for Ssd1306 {
    fn default() -> Self {
        Self::new()
    }
}

impl Ssd1306 {
    pub const fn new() -> Self {
        Self {
            frame: [0; WIDTH * PAGES],
            initialised: false,
        }
    }

    /// Rebuild and push the seven status lines.
    pub fn update(&mut self, i2c: &mut LedI2c, state: &State, out: &OutputState) {
        if !self.initialised {
            if i2c.write(ADDR, INIT).is_err() {
                // Retry on the next 5 Hz update after a transient NACK.
                return;
            }
            self.initialised = true;
        }

        self.frame.fill(0);
        let bpm = state.bank.global.bpm.max(0.0) as u32;
        let master = (out.master_volume * 100.0).clamp(0.0, 100.0) as u32;
        let cutoff = out.patch.mapped(ParamId::Cutoff);
        let resonance = (out.patch.mapped(ParamId::Resonance) * 100.0).clamp(0.0, 100.0) as u32;
        let tune = out.patch.mapped(ParamId::VcoTune) as i32;
        let pulse = (out.patch.mapped(ParamId::PulseWidth) * 100.0).clamp(0.0, 100.0) as u32;
        let lfo = out.patch.mapped(ParamId::LfoRate).max(0.0);

        let mut value = [0u8; 10];
        let (line, len) = line_with_u32("BPM", bpm, &mut value);
        self.draw_line(0, 0, &line[..len]);
        let (line, len) = line_with_percent("MASTER", master, &mut value);
        self.draw_line(0, 8, &line[..len]);
        let (line, len) = line_with_cutoff("CUTOFF", cutoff, &mut value);
        self.draw_line(0, 16, &line[..len]);
        let (line, len) = line_with_percent("RES", resonance, &mut value);
        self.draw_line(0, 24, &line[..len]);
        let (line, len) = line_with_tune("TUNE", tune, &mut value);
        self.draw_line(0, 32, &line[..len]);
        let (line, len) = line_with_percent("PW", pulse, &mut value);
        self.draw_line(0, 40, &line[..len]);
        let (line, len) = line_with_lfo("LFO", lfo, &mut value);
        self.draw_line(0, 48, &line[..len]);

        // Horizontal addressing covers the whole panel in one command pair;
        // then one 0x40 control byte per page carries 128 pixels.
        let _ = i2c.write(ADDR, &[0x00, 0x21, 0, 127, 0x22, 0, 7]);
        for page in 0..PAGES {
            let mut buf = [0u8; 129];
            buf[0] = 0x40;
            buf[1..].copy_from_slice(&self.frame[page * WIDTH..(page + 1) * WIDTH]);
            let _ = i2c.write(ADDR, &buf);
        }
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
            self.frame[(y / 8) * WIDTH + x] |= 1 << (y % 8);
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

fn line_with_tune(label: &str, cents: i32, buf: &mut [u8; 10]) -> ([u8; 21], usize) {
    let (mut line, mut len) = line_start(label.as_bytes());
    line[len] = if cents >= 0 { b'+' } else { b'-' };
    len += 1;
    let a = push_u32(buf, cents.unsigned_abs());
    line[len..len + a].copy_from_slice(&buf[..a]);
    len += a;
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

/// 5x7 column font, LSB at the top. Only the characters used by the status
/// lines are present; anything else is drawn as a space.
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
    fn u32_number_writes_in_order() {
        let mut buf = [0u8; 10];
        let n = push_u32(&mut buf, 120);
        assert_eq!(&buf[..n], b"120");
    }
}
