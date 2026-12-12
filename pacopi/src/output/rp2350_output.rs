//! RP2350 audio output: a PIO SPI shifter and a DMA-fed ring.
//!
//! DMA reads framed samples continuously. Keep only a few milliseconds of
//! audio queued, and replace consumed words with midscale silence so a late
//! control tick doesn't play old contents at the write cursor.

use core::sync::atomic::{Ordering, fence};

use super::ring_cursor::{BLOCK, Cursor, Fade, WORDS, advance};
use super::{OutputState, PacopiOutput};

/// MCP4921 frame: unbuffered reference, gain x1, active.
const DAC_BASE: u16 = 0x3000;
const SILENCE_FRAME: u32 = (DAC_BASE as u32 | 2048) << 16;

pub const RING_WORDS: usize = WORDS;
pub const BLOCK_WORDS: usize = BLOCK;

/// DMA source ring. Hardware wrapping needs size alignment in bytes.
#[repr(align(16384))]
struct AudioRing([u32; RING_WORDS]);

const _: () = assert!(size_of::<AudioRing>() == RING_WORDS * size_of::<u32>());
const _: () = assert!(align_of::<AudioRing>() == size_of::<AudioRing>());

static mut AUDIO_RING: AudioRing = AudioRing([SILENCE_FRAME; RING_WORDS]);

/// Address of the DMA ring for the DMA channel setup in `main`.
pub fn ring_ptr() -> *mut u32 {
    unsafe { core::ptr::addr_of_mut!(AUDIO_RING.0).cast::<u32>() }
}

fn read_cursor() -> usize {
    let dma = unsafe { &*rp235x_hal::pac::DMA::ptr() };
    let read_address = dma.ch(0).ch_read_addr().read().bits();
    let byte_offset = read_address.wrapping_sub(ring_ptr() as u32) as usize;
    (byte_offset / size_of::<u32>()) & (RING_WORDS - 1)
}

fn clear_words(start: usize, count: usize) {
    let base = ring_ptr();
    for offset in 0..count {
        // DMA is the only other user. It reads aligned words, never writes.
        unsafe {
            base.add(advance(start, offset))
                .write_volatile(SILENCE_FRAME)
        };
    }
}

/// Hardware sink. Create it after starting DMA against the initial silent ring.
pub struct Rp2350Output {
    cursor: Cursor,
    fade: Fade,
    underruns: u32,
    dropped_words: u32,
}

impl Rp2350Output {
    pub fn new() -> Self {
        Self {
            cursor: Cursor::new(read_cursor()),
            fade: Fade::default(),
            underruns: 0,
            dropped_words: 0,
        }
    }

    pub fn underruns(&self) -> u32 {
        self.underruns
    }

    pub fn dropped_words(&self) -> u32 {
        self.dropped_words
    }

    pub fn fade_to_silence(&mut self, muted: bool) {
        self.fade.set_muted(muted);
    }

    /// Silence the DAC during a synchronous flash operation. Rebase again
    /// when it returns, since DMA kept running and may have made a full lap.
    pub fn mute(&mut self) {
        self.fade.reset();
        clear_words(0, RING_WORDS);
        fence(Ordering::Release);
        self.reprime();
    }

    /// Only valid when the ring is already silent.
    pub fn reprime(&mut self) {
        self.cursor = Cursor::new(read_cursor());
    }

    /// DMA may have lapped the CPU; the wrapping address alone can't tell.
    pub fn recover_after_long_pause(&mut self) {
        self.underruns = self.underruns.wrapping_add(1);
        self.mute();
    }
}

impl Default for Rp2350Output {
    fn default() -> Self {
        Self::new()
    }
}

impl PacopiOutput for Rp2350Output {
    fn apply(&mut self, _state: &OutputState) {}

    fn write_block(&mut self, codes: &[u16]) {
        let prev = self.cursor.read;
        let (consumed, late) = self.cursor.observe(read_cursor());
        clear_words(prev, consumed);
        if late {
            self.underruns = self.underruns.wrapping_add(1);
            self.fade.reset();
        }

        let base = ring_ptr();
        let accepted = codes.len().min(self.cursor.room());
        self.dropped_words = self
            .dropped_words
            .wrapping_add((codes.len() - accepted) as u32);
        for code in &codes[..accepted] {
            let code = self.fade.process(code & 0x0FFF);
            let word = u32::from(DAC_BASE | code) << 16;
            unsafe { base.add(self.cursor.write).write_volatile(word) };
            self.cursor.write = advance(self.cursor.write, 1);
        }
        fence(Ordering::Release);
    }
}
