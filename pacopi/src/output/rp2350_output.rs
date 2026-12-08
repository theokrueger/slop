//! RP2350 audio output: a PIO SPI shifter and a DMA-fed ring.
//!
//! The MCP4921 frame is `0 0 1 1 D11..D0` (channel A, unbuffered, gain x1).
//! PIO0 shifts each frame MSB-first, driving SCK/MOSI/CS; DMA continuously
//! reads framed words from [`AUDIO_RING`] to the PIO TX FIFO. The 1 kHz control
//! loop renders 48 samples into the ring each tick, so the audio path no longer
//! needs a 48 kHz CPU interrupt.
//!
//! The ring is intentionally half-full of silence at boot: DMA starts at the
//! beginning while the writer starts at the midpoint, giving the control loop
//! ~42 ms of slack before the first rendered samples are consumed.

use core::sync::atomic::{Ordering, fence};

use super::{OutputState, PacopiOutput};

/// MCP4921 frame: channel A, unbuffered, gain x1, active.
const DAC_BASE: u16 = 0x3000;

/// u32 words in the DMA ring.
pub const RING_WORDS: usize = 4096;

const SILENCE_FRAME: u32 = (DAC_BASE as u32 | 2048) << 16;

/// DMA source ring. Initialized to silence; the writer starts at the midpoint.
#[repr(align(16384))]
struct AudioRing([u32; RING_WORDS]);

static mut AUDIO_RING: AudioRing = AudioRing([SILENCE_FRAME; RING_WORDS]);

/// Address of the DMA ring for the DMA channel setup in `main`.
pub fn ring_ptr() -> *mut u32 {
    unsafe { core::ptr::addr_of_mut!(AUDIO_RING.0) as *mut u32 }
}

/// Hardware wave generator.
pub struct Rp2350Output {
    write: usize,
}

impl Rp2350Output {
    pub fn new() -> Self {
        Self {
            write: RING_WORDS / 2,
        }
    }

    /// Words that can be written without passing the DMA read pointer.
    ///
    /// One slot stays empty so a full ring remains distinguishable from an
    /// empty one. If the control loop runs late, excess catch-up samples are
    /// dropped instead of overwriting audio that the DAC has not played yet.
    fn free_words(&self) -> usize {
        let dma = unsafe { &*rp235x_hal::pac::DMA::ptr() };
        let read_address = dma.ch(0).ch_read_addr().read().bits();
        let byte_offset = read_address.wrapping_sub(ring_ptr() as u32) as usize;
        let read = (byte_offset / core::mem::size_of::<u32>()) & (RING_WORDS - 1);
        let used = (self.write + RING_WORDS - read) & (RING_WORDS - 1);
        RING_WORDS - 1 - used
    }

    /// Queue one 12-bit code as an MCP4921 frame.
    #[inline(always)]
    fn write_code(&mut self, code: u16) {
        let word = u32::from(DAC_BASE | (code & 0x0FFF)) << 16;
        let base = unsafe { core::ptr::addr_of_mut!(AUDIO_RING.0) as *mut u32 };
        // The DMA reader is the only other user; a volatile store prevents the
        // compiler from folding ring slots that DMA observes.
        unsafe { base.add(self.write).write_volatile(word) };
        self.write += 1;
        if self.write == RING_WORDS {
            self.write = 0;
        }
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
        let free = self.free_words();
        for code in codes.iter().take(free) {
            self.write_code(*code);
        }
        // Publish the block before the DMA can advance into it.
        fence(Ordering::Release);
    }
}
