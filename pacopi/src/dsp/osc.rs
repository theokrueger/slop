//! Phase-accumulator oscillator, branchless waveform blending and PolyBLEP.
//!
//! The SH-101 is not a waveform *selector*: its source mixer sums the pulse,
//! saw, sub-oscillator and noise continuously. That is convenient here — all
//! four sources are computed every sample and mixed by level, so there is no
//! per-sample branch to switch between them.
//!
//! Anti-aliasing: saw and pulse use PolyBLEP. The polynomial is evaluated only
//! near an edge and the result is selected with integer masks, so the inner loop
//! still has no branch.

use super::{fract, mask, mask_lt, select};

/// One oscillator's mutable state, one per voice.
#[derive(Clone, Copy, Debug)]
pub struct Osc {
    /// Main phase, `0.0..1.0`.
    pub phase: f32,
    /// Last phase increment, cached for PolyBLEP (and the sub-oscillator).
    pub inc: f32,
    /// Reciprocal of `inc`, cached so PolyBLEP does no division.
    pub inv_inc: f32,
    /// Completed main-oscillator cycles, low two bits. A divider needs a
    /// period longer than one cycle, which `phase` alone cannot express.
    pub cycles: u32,
}

impl Default for Osc {
    fn default() -> Self {
        Self {
            phase: 0.0,
            inc: 0.0,
            inv_inc: 0.0,
            cycles: 0,
        }
    }
}

impl Osc {
    /// Advance the phase by `inc` cycles and wrap into `0.0..1.0`.
    #[inline(always)]
    pub fn advance(&mut self, inc: f32) {
        self.inc = inc;
        self.inv_inc = 1.0 / inc.max(1e-9);
        let next = self.phase + inc;
        // A wrap is a main-cycle boundary; the sub-oscillator divider counts
        // them. `(bool as u32)` is a compare-and-set, not a jump.
        self.cycles = self.cycles.wrapping_add((next >= 1.0) as u32);
        self.phase = fract(next);
    }

    /// Sawtooth in `-1.0..=1.0`, band-limited by PolyBLEP.
    #[inline(always)]
    pub fn saw(&self) -> f32 {
        let x = 2.0 * self.phase - 1.0;
        x - polyblep(self.phase, self.inc, self.inv_inc)
    }

    /// Variable-width pulse in `-1.0..=1.0`, band-limited at both edges.
    #[inline(always)]
    pub fn pulse(&self, width: f32) -> f32 {
        let high = self.phase < width;
        let base = select(mask(high), 1.0, -1.0);
        // Second edge position, wrapped into 0..1 without a branch.
        let t2 = fract(self.phase - width);
        base + polyblep(self.phase, self.inc, self.inv_inc) - polyblep(t2, self.inc, self.inv_inc)
    }

    /// Sub-oscillator. `mode` is 0 = one octave square, 1 = two octave square,
    /// 2 = two octave narrow pulse. All three are computed and blended with
    /// masks so the mode can change without a branch.
    ///
    /// The sub is a divider clocked by the main oscillator's wraps: an octave
    /// down toggles every main cycle (period 2), two octaves down every two
    /// (period 4), and the narrow mode is high for one of those four cycles.
    #[inline(always)]
    pub fn sub(&self, mode: u8) -> f32 {
        let one_oct = select(mask((self.cycles & 1) == 0), 1.0, -1.0);
        let two_oct = select(mask((self.cycles & 3) < 2), 1.0, -1.0);
        let narrow = select(mask((self.cycles & 3) == 0), 1.0, -1.0);
        let m0 = mask(mode == 0);
        let m1 = mask(mode == 1);
        // mode 2 (and anything out of range) falls through to the narrow pulse.
        select(m0, one_oct, select(m1, two_oct, narrow))
    }
}

/// PolyBLEP residual for a discontinuity at phase 0.
///
/// `t` is the current phase and `dt` the increment. Outside the two one-sample
/// windows around the edge the residual is exactly zero.
#[inline(always)]
pub fn polyblep(t: f32, dt: f32, inv_dt: f32) -> f32 {
    // t < dt
    let a = t * inv_dt;
    let first = 2.0 * a - a * a - 1.0;
    // t > 1 - dt
    let b = (t - 1.0) * inv_dt + 1.0;
    let second = b * b;
    select(mask_lt(t, dt), first, 0.0) + select(mask(t > 1.0 - dt), second, 0.0)
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn run(osc: &mut Osc, inc: f32, n: usize, f: impl Fn(&Osc) -> f32) -> std::vec::Vec<f32> {
        let mut out = std::vec::Vec::with_capacity(n);
        for _ in 0..n {
            osc.advance(inc);
            out.push(f(osc));
        }
        out
    }

    #[test]
    fn saw_spans_the_full_range() {
        let mut osc = Osc::default();
        let out = run(&mut osc, 1.0 / 128.0, 128, Osc::saw);
        let min = out.iter().copied().fold(f32::INFINITY, f32::min);
        let max = out.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert!(min < -0.98, "min {min}");
        assert!(max > 0.98, "max {max}");
    }

    #[test]
    fn pulse_width_controls_duty_cycle() {
        let mut osc = Osc::default();
        let mut high = 0;
        for _ in 0..1000 {
            osc.advance(1.0 / 1000.0);
            if osc.pulse(0.25) > 0.0 {
                high += 1;
            }
        }
        // 250 high samples plus/minus the BLEP transitions.
        assert!((225..=275).contains(&high), "high {high}");
    }

    #[test]
    fn sub_modes_select_the_right_divider_phase() {
        let mut osc = Osc {
            cycles: 0,
            ..Osc::default()
        };
        assert_eq!(osc.sub(0), 1.0);
        assert_eq!(osc.sub(1), 1.0);
        assert_eq!(osc.sub(2), 1.0);

        osc.cycles = 1;
        assert_eq!(osc.sub(0), -1.0);
        assert_eq!(osc.sub(1), 1.0);
        assert_eq!(osc.sub(2), -1.0);

        osc.cycles = 2;
        assert_eq!(osc.sub(0), 1.0);
        assert_eq!(osc.sub(1), -1.0);
        assert_eq!(osc.sub(2), -1.0);

        osc.cycles = 3;
        assert_eq!(osc.sub(0), -1.0);
        assert_eq!(osc.sub(1), -1.0);
        assert_eq!(osc.sub(2), -1.0);
    }

    #[test]
    fn sub_divider_runs_at_half_and_quarter_rate() {
        fn transitions(mode: u8) -> usize {
            let mut osc = Osc::default();
            let inc = 1.0 / 64.0;
            let mut last = osc.sub(mode);
            let mut count = 0;
            for _ in 0..(64 * 32) {
                osc.advance(inc);
                let now = osc.sub(mode);
                if (now > 0.0) != (last > 0.0) {
                    count += 1;
                }
                last = now;
            }
            count
        }

        // 32 main cycles: f/2 toggles every cycle (32 edges), f/4 every two
        // cycles (16 edges), and the narrow f/4 pulse also every two.
        assert_eq!(transitions(0), 32);
        assert_eq!(transitions(1), 16);
        assert_eq!(transitions(2), 16);
    }

    #[test]
    fn polyblep_is_zero_away_from_edges() {
        let inc = 1.0 / 100.0;
        assert_eq!(polyblep(0.5, inc, 100.0), 0.0);
        assert!(polyblep(0.001, inc, 100.0) != 0.0);
        assert!(polyblep(0.999, inc, 100.0) != 0.0);
    }

    #[test]
    fn phase_stays_in_range_for_odd_increments() {
        let mut osc = Osc::default();
        for _ in 0..10_000 {
            osc.advance(0.037);
            assert!((0.0..1.0).contains(&osc.phase), "phase {}", osc.phase);
        }
    }
}
