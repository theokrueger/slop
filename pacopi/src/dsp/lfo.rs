//! LFO / clock source: triangle, square and noise.
//!
//! One LFO per voice. Its three waveforms are computed and blended with masks,
//! so changing waveform is not a per-sample branch. The sequencer/arpeggiator
//! clock is separate: it comes from the global BPM knob and the sequence
//! division in [`crate::state`], so modulation speed and tempo are independent.

use super::{SAMPLE_RATE, fract, mask, mask_eq_u32, next_noise, select};

/// LFO waveform index, in panel order.
pub const LFO_TRIANGLE: u8 = 0;
pub const LFO_SQUARE: u8 = 1;
pub const LFO_NOISE: u8 = 2;

/// One LFO.
#[derive(Clone, Copy, Debug)]
pub struct Lfo {
    pub phase: f32,
    /// Noise generator state.
    pub rng: u32,
    /// Set when the LFO wrapped on the last sample.
    pub wrapped: bool,
}

impl Default for Lfo {
    fn default() -> Self {
        Self {
            phase: 0.0,
            rng: 0x9e37_79b9,
            wrapped: false,
        }
    }
}

impl Lfo {
    /// Advance one sample and return the blended output in `-1.0..=1.0`.
    ///
    /// `rate_hz` is 0.1–30 Hz, `wave` one of the `LFO_*` constants.
    #[inline(always)]
    pub fn tick(&mut self, rate_hz: f32, wave: u8) -> f32 {
        let old = self.phase;
        self.phase = fract(self.phase + rate_hz / SAMPLE_RATE);
        let did_wrap = self.phase < old;
        self.wrapped = did_wrap;

        // One noise draw per sample keeps the NOISE waveform cheap.
        let noise = next_noise(&mut self.rng);

        let tri = 1.0 - 4.0 * abs(self.phase - 0.5);
        let square = select(mask(self.phase < 0.5), 1.0, -1.0);

        let m0 = mask_eq_u32(wave as u32, LFO_TRIANGLE as u32);
        let m1 = mask_eq_u32(wave as u32, LFO_SQUARE as u32);
        select(m0, tri, select(m1, square, noise))
    }
}

/// `|x|` without `std`'s `f32::abs` (the firmware is `no_std`).
#[inline(always)]
pub fn abs(x: f32) -> f32 {
    f32::from_bits(x.to_bits() & 0x7fff_ffff)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn triangle_is_bounded_and_symmetric() {
        let mut lfo = Lfo::default();
        let mut min = f32::INFINITY;
        let mut max = f32::NEG_INFINITY;
        let mut sum = 0.0;
        for _ in 0..48_000 {
            let v = lfo.tick(10.0, LFO_TRIANGLE);
            min = min.min(v);
            max = max.max(v);
            sum += v;
            assert!(v.abs() <= 1.001);
        }
        assert!((min + 1.0).abs() < 0.01, "min {min}");
        assert!((max - 1.0).abs() < 0.01, "max {max}");
        assert!(sum.abs() / 48_000.0 < 0.02);
    }

    #[test]
    fn square_spends_half_its_time_high() {
        let mut lfo = Lfo::default();
        let mut high = 0;
        for _ in 0..48_000 {
            if lfo.tick(10.0, LFO_SQUARE) > 0.0 {
                high += 1;
            }
        }
        assert!((23_500..=24_500).contains(&high), "high {high}");
    }

    #[test]
    fn noise_is_white_and_bounded() {
        let mut lfo = Lfo::default();
        let mut sum = 0.0;
        let mut sq = 0.0;
        for _ in 0..48_000 {
            let v = lfo.tick(10.0, LFO_NOISE);
            assert!((-1.0..=1.0).contains(&v));
            sum += v;
            sq += v * v;
        }
        assert!(sum.abs() / 48_000.0 < 0.02);
        assert!((sq / 48_000.0 - 1.0 / 3.0).abs() < 0.02);
    }

    #[test]
    fn rate_is_accurate() {
        let mut lfo = Lfo::default();
        let mut wraps = 0i32;
        for _ in 0..48_000 {
            let _ = lfo.tick(30.0, LFO_TRIANGLE);
            if lfo.wrapped {
                wraps += 1;
            }
        }
        assert!((wraps - 30).abs() <= 2, "wraps {wraps}");
    }
}
