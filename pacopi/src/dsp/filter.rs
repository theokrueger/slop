//! Filters: a 4-pole TPT ladder low-pass and a 1-pole TPT high-pass.
//!
//! The SH-101's IR3109 is a 4-pole (24 dB/oct) resonant low-pass. The model here
//! is a topology-preserving-transform ladder: four one-pole stages with
//! zero-delay negative feedback. It self-oscillates in the top ~10% of the
//! Resonance control.
//!
//! The per-sample path has no branches and no transcendental calls. Cutoff and
//! resonance enter as precomputed coefficients (`g`, `k`); envelope/LFO/key
//! modulation is applied to `g` with a cheap linear-in-`g` law, which keeps the
//! modulation smooth without a `tan` per sample.

use super::{clamp, soft_clip};

/// Four-pole ladder low-pass.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ladder {
    /// Integrator states for the four poles.
    s: [f32; 4],
}

impl Ladder {
    /// Process one sample.
    ///
    /// `g` is the TPT one-pole coefficient (`0.0..1.0`), `k` the resonance
    /// coefficient (`0.0..=4.0`). The loop drive is soft-clipped to bound
    /// self-oscillation.
    #[inline(always)]
    pub fn process(&mut self, input: f32, g: f32, k: f32) -> f32 {
        // Each pole is y = g*x + (1-g)*s, so the last pole is g^4*u + state_out.
        // Solve the small-signal loop against that *current* output. Using
        // s[3] instead feeds back the integrator's near-Nyquist state swing.
        let g2 = g * g;
        let g4 = g2 * g2;
        let state_out = (1.0 - g) * (self.s[3] + g * (self.s[2] + g * (self.s[1] + g * self.s[0])));

        // With loop gain K, the small-signal poles in cutoff-normalized
        // analog coordinates satisfy (1+p)^4 = -K. The rightmost pair crosses
        // the imaginary axis at K=4, p=±j, so the bilinear transform puts
        // onset at the programmed cutoff for any fixed g, not at Nyquist.
        let loop_gain = k * (1.0 / 0.9);
        // The cubic has slope 1.5, so the linear loop is u = 1.5*input - K*y3.
        // Divide the solved drive by 1.5 before clipping to retain that
        // linearization and bound u without an iterative nonlinear solve.
        let u = soft_clip((input - (2.0 / 3.0) * loop_gain * state_out) / (1.0 + loop_gain * g4));

        // Four TPT one-poles. `g` here is already G = g/(1+g).
        let v0 = (u - self.s[0]) * g;
        let y0 = v0 + self.s[0];
        self.s[0] = y0 + v0;

        let v1 = (y0 - self.s[1]) * g;
        let y1 = v1 + self.s[1];
        self.s[1] = y1 + v1;

        let v2 = (y1 - self.s[2]) * g;
        let y2 = v2 + self.s[2];
        self.s[2] = y2 + v2;

        let v3 = (y2 - self.s[3]) * g;
        let y3 = v3 + self.s[3];
        self.s[3] = y3 + v3;

        // Keep the output in range while the poles ring.
        soft_clip(y3)
    }
}

/// One-pole TPT high-pass, non-resonant (the SH-101 has no HPF; this is an
/// addition, useful for thinning pads and removing DC).
#[derive(Clone, Copy, Debug, Default)]
pub struct OnePoleHighPass {
    lp: f32,
}

impl OnePoleHighPass {
    /// `g` is the TPT coefficient from the cutoff.
    #[inline(always)]
    pub fn process(&mut self, input: f32, g: f32) -> f32 {
        let v = (input - self.lp) * g;
        let y = v + self.lp;
        self.lp = y + v;
        input - y
    }
}

/// A DC blocker for the final mix. One-pole high-pass at ~12 Hz.
#[derive(Clone, Copy, Debug, Default)]
pub struct DcBlocker {
    prev_in: f32,
    prev_out: f32,
}

impl DcBlocker {
    #[inline(always)]
    pub fn process(&mut self, input: f32) -> f32 {
        // y[n] = x[n] - x[n-1] + R*y[n-1], R = 0.9995 at 48 kHz (~16 Hz).
        let y = input - self.prev_in + 0.9995 * self.prev_out;
        self.prev_in = input;
        self.prev_out = y;
        y
    }
}

/// Map a resonance knob `0.0..=1.0` to the ladder's `k` coefficient.
#[inline(always)]
pub fn resonance_feedback(resonance: f32) -> f32 {
    clamp(resonance, 0.0, 1.0) * 4.0
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::dsp::{SAMPLE_RATE, tpt_g};

    /// Peak-to-peak of a sine passed through a filter, after settling.
    fn response(freq: f32, cutoff: f32, res: f32) -> f32 {
        let mut filt = Ladder::default();
        let g = tpt_g(cutoff, SAMPLE_RATE);
        let k = resonance_feedback(res);
        let inc = freq / SAMPLE_RATE;
        let mut phase = 0.0f32;
        let mut min = f32::INFINITY;
        let mut max = f32::NEG_INFINITY;
        for i in 0..48_000 {
            // Small-signal: keep the filter out of the soft-clip knee.
            let x = 0.1 * libm::sinf(core::f32::consts::TAU * phase);
            phase = (phase + inc).fract();
            let y = filt.process(x, g, k);
            if i > 24_000 {
                min = min.min(y);
                max = max.max(y);
            }
        }
        max - min
    }

    #[test]
    fn low_pass_passes_dc_and_cuts_highs() {
        let low = response(100.0, 1_000.0, 0.0);
        let mid = response(1_000.0, 1_000.0, 0.0);
        let high = response(8_000.0, 1_000.0, 0.0);
        assert!(low > 0.2, "low {low}");
        assert!(mid > high, "1k {mid} should beat 8k {high}");
        // Four poles at 8 kHz against a 1 kHz cutoff: well down.
        assert!(high < 0.05, "high {high}");
    }

    #[test]
    fn resonance_peaks_at_the_cutoff() {
        let flat = response(1_000.0, 1_000.0, 0.0);
        let resonant = response(1_000.0, 1_000.0, 0.85);
        assert!(resonant > flat * 2.0, "res {resonant} flat {flat}");
    }

    #[test]
    fn max_modulated_cutoff_stays_quiet_below_self_oscillation() {
        // Voice::sample can hit this clamp with envelope/LFO modulation even
        // though tpt_g alone does not go this high. A small impulse seeds the
        // old Nyquist mode; a full-scale impulse also exercises saturation.
        for res in [0.25, 0.85] {
            for impulse in [1.0e-3, 1.0] {
                let mut filt = Ladder::default();
                let k = resonance_feedback(res);
                let mut tail_peak = 0.0f32;
                for i in 0..48_000 {
                    let y = filt.process(if i == 0 { impulse } else { 0.0 }, 0.995, k);
                    assert!(y.is_finite());
                    if i >= 47_000 {
                        tail_peak = tail_peak.max(y.abs());
                    }
                }
                assert!(
                    tail_peak < 1.0e-4,
                    "res {res} impulse {impulse}: tail peak {tail_peak}"
                );
            }
        }
    }

    #[test]
    fn high_cutoff_still_passes_highs_with_resonance() {
        let mut filt = Ladder::default();
        let g = tpt_g(20_000.0, SAMPLE_RATE);
        let k = resonance_feedback(0.25);
        let amplitude = 0.001;
        let samples = 2_400;
        let mut in_phase = 0.0f32;
        let mut quadrature = 0.0f32;
        let mut energy = 0.0f32;
        for i in 0..2 * samples {
            // The 18 kHz tone repeats every eight samples at 48 kHz.
            let phase = core::f32::consts::TAU * (i % 8) as f32 * (18_000.0 / SAMPLE_RATE);
            let sin = libm::sinf(phase);
            let y = filt.process(amplitude * sin, g, k);
            if i >= samples {
                in_phase += y * sin;
                quadrature += y * libm::cosf(phase);
                energy += y * y;
            }
        }
        // Project onto the input tone; a high output peak alone could be an
        // unrelated oscillation. Require gain and negligible off-tone energy.
        let input_energy = 0.5 * amplitude * amplitude * samples as f32;
        let tone_energy = (2.0 / samples as f32) * (in_phase * in_phase + quadrature * quadrature);
        assert!(
            tone_energy > input_energy,
            "18 kHz tone energy {tone_energy}"
        );
        assert!(
            tone_energy > 0.99 * energy,
            "tone {tone_energy}, total {energy}"
        );
    }

    #[test]
    fn self_oscillation_is_bounded() {
        let mut filt = Ladder::default();
        let g = tpt_g(200.0, SAMPLE_RATE);
        let k = resonance_feedback(1.0);
        let mut peak = 0.0f32;
        let mut tail_peak = 0.0f32;
        let mut crossings = 0;
        let mut prev = 0.0f32;
        for i in 0..96_000 {
            // A tiny impulse gives the resonant pole something to grow from,
            // standing in for thermal noise in the analog circuit.
            let x = if i == 0 { 1.0e-3 } else { 0.0 };
            let y = filt.process(x, g, k);
            peak = peak.max(y.abs());
            if i >= 48_000 {
                tail_peak = tail_peak.max(y.abs());
                crossings += usize::from((prev < 0.0) != (y < 0.0));
            }
            prev = y;
        }
        assert!(
            tail_peak > 0.3,
            "should sustain self-oscillation, tail peak {tail_peak}"
        );
        assert!(peak <= 1.01, "must stay bounded, peak {peak}");
        assert!(
            (380..=420).contains(&crossings),
            "expected ~200 Hz, {crossings} crossings/s"
        );
    }

    #[test]
    fn high_pass_removes_dc_and_passes_highs() {
        let mut hp = OnePoleHighPass::default();
        let g = tpt_g(1_000.0, SAMPLE_RATE);
        let mut dc = 0.0;
        for _ in 0..48_000 {
            dc = hp.process(1.0, g);
        }
        assert!(dc.abs() < 0.001, "dc {dc}");

        let mut hp = OnePoleHighPass::default();
        let mut peak = 0.0f32;
        for i in 0..48_000 {
            let x = libm::sinf(core::f32::consts::TAU * 8_000.0 * i as f32 / SAMPLE_RATE);
            let y = hp.process(x, g);
            if i > 24_000 {
                peak = peak.max(y.abs());
            }
        }
        assert!(peak > 0.8, "8 kHz peak {peak}");
    }

    #[test]
    fn dc_blocker_removes_a_constant_offset() {
        let mut dc = DcBlocker::default();
        let mut y = 0.0;
        for _ in 0..48_000 {
            y = dc.process(0.5);
        }
        assert!(y.abs() < 0.01, "residual {y}");
    }
}
