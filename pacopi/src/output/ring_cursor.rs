//! Cursor bookkeeping shared between the DMA sink and host tests.

pub(super) const WORDS: usize = 4096;
pub(super) const BLOCK: usize = 48;
const LEAD: usize = 2 * BLOCK;
const MAX_QUEUED: usize = 4 * BLOCK;
// Leave time for the CPU to write a block even if this poll is late.
const GUARD: usize = 8;

pub(super) const fn advance(index: usize, words: usize) -> usize {
    (index + words) & (WORDS - 1)
}

const fn distance(from: usize, to: usize) -> usize {
    to.wrapping_sub(from) & (WORDS - 1)
}

pub(super) struct Cursor {
    pub read: usize,
    pub write: usize,
}

impl Cursor {
    pub const fn new(read: usize) -> Self {
        Self {
            read,
            write: advance(read, LEAD),
        }
    }

    /// Observe DMA progress since the last block. Return the number of
    /// consumed words to erase (starting at the old read cursor) and whether
    /// DMA caught, or is too close to, the writer. Between observations DMA
    /// must not make a full lap; the control loop handles long pauses.
    pub fn observe(&mut self, read: usize) -> (usize, bool) {
        let consumed = distance(self.read, read);
        let queued = distance(self.read, self.write);
        let late = queued.saturating_sub(consumed) < GUARD;
        self.read = read;
        if late {
            self.write = advance(read, LEAD);
        }
        (consumed.min(queued), late)
    }

    pub fn room(&self) -> usize {
        MAX_QUEUED - distance(self.read, self.write)
    }
}

/// A 64-sample (~1.33 ms) linear ramp about DAC midscale. Integer
/// scaling avoids a per-sample float conversion or general division.
#[derive(Default)]
pub(super) struct Fade {
    gain: i32,
    muted: bool,
}

impl Fade {
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    pub fn reset(&mut self) {
        self.gain = 0;
    }

    pub fn process(&mut self, code: u16) -> u16 {
        if self.muted {
            self.gain = (self.gain - 1).max(0);
        } else if self.gain == 64 {
            return code;
        } else {
            self.gain += 1;
        }
        let sample = i32::from(code) - 2048;
        (2048 + (sample * self.gain / 64)) as u16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_reaches_midscale_without_changing_dac_polarity() {
        let mut fade = Fade::default();
        for gain in 1..=64 {
            assert_eq!(fade.process(0), 2048 - 32 * gain);
        }
        assert_eq!(fade.process(4095), 4095);
        fade.set_muted(true);
        for gain in (0..64).rev() {
            assert_eq!(i32::from(fade.process(4095)), 2048 + 2047 * gain / 64);
        }
        assert_eq!(fade.process(0), 2048);
        fade.set_muted(false);
        assert_eq!(fade.process(0), 2016);
        fade.reset();
        assert_eq!(fade.process(0), 2016);
    }

    #[test]
    fn keeps_two_blocks_of_headroom_across_wraps() {
        let mut cursor = Cursor::new(WORDS - 12);
        for _ in 0..2 * WORDS / BLOCK {
            let read = advance(cursor.read, BLOCK);
            assert_eq!(cursor.observe(read), (BLOCK, false));
            assert!(cursor.room() >= BLOCK);
            cursor.write = advance(cursor.write, BLOCK);
            assert_eq!(distance(read, cursor.write), 2 * BLOCK);
        }
    }

    #[test]
    fn an_overtaken_writer_is_rebased_not_mistaken_for_a_full_ring() {
        let old_read = WORDS - 12;
        let mut cursor = Cursor::new(old_read);
        let read = advance(old_read, 3 * BLOCK);
        assert_eq!(cursor.observe(read), (2 * BLOCK, true));
        assert_eq!(distance(read, cursor.write), 2 * BLOCK);
        assert!(cursor.room() >= BLOCK);
    }

    #[test]
    fn never_writes_immediately_in_front_of_dma() {
        let mut cursor = Cursor::new(0);
        assert_eq!(cursor.observe(LEAD - GUARD + 1), (LEAD - GUARD + 1, true));
    }
}
