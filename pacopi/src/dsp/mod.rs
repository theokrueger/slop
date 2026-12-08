//! Branchless-friendly DSP primitives shared by the simulator and the RP2350.
//!
//! Why so much bit twiddling: the audio inner loop must not branch per sample.
//! Cortex-M33 has a single-precision FPU but its branch predictor is tiny, and
//! every mispredicted branch in a 48 kHz call chain is audible jitter. The
//! helpers below turn comparisons into masks (`0x0000_0000` / `0xFFFF_FFFF`) and
//! select with integer bit operations, which compile to `setcc`/`and`/`orr`
//! without a jump. Control-rate code (parameter mapping, note scheduling,
//! envelopes' stage changes) is free to branch — it runs at 1 kHz, not 48 kHz.
//!
//! Everything here is `no_std`, allocation-free and deterministic: the same
//! inputs produce bit-identical outputs on the host and on the RP2350. The one
//! exception is `libm`'s `tanf`/`expf` at control rate, which is deterministic
//! for a fixed `libm` version and used only to derive coefficients.

use core::f32::consts::PI;

pub mod engine;
pub mod env;
pub mod filter;
pub mod lfo;
pub mod osc;
pub mod voice;

/// Audio sample rate used by both targets.
pub const SAMPLE_RATE: f32 = 48_000.0;

/// Control rate: parameter snapshots and sequencer/arp clocks, in Hz.
pub const CONTROL_RATE: f32 = 1_000.0;

/// Number of independent monophonic instruments.
pub const MAX_VOICES: usize = 1;

/// All-ones when `condition` is true, zero otherwise. No branch.
#[inline(always)]
pub const fn mask(condition: bool) -> u32 {
    // `as u32` is 0/1; negating gives 0 / 0xFFFF_FFFF.
    (condition as u32).wrapping_neg()
}

/// All-ones when `a < b`, zero otherwise.
#[inline(always)]
pub fn mask_lt(a: f32, b: f32) -> u32 {
    mask(b > a)
}

/// All-ones when the two integers are equal, zero otherwise.
#[inline(always)]
pub const fn mask_eq_u32(a: u32, b: u32) -> u32 {
    // Normalise a non-zero XOR to its sign bit, then turn "zero" into all ones.
    let diff = a ^ b;
    ((diff | diff.wrapping_neg()) >> 31).wrapping_sub(1)
}

/// Select `a` when the mask is all-ones, `b` when it is zero.
#[inline(always)]
pub const fn select(mask: u32, a: f32, b: f32) -> f32 {
    f32::from_bits((a.to_bits() & mask) | (b.to_bits() & !mask))
}

/// Branchless clamp to `0.0..=1.0`. Keeps the `max`/`min` form deliberately:
/// unlike `f32::clamp`, it maps NaN to 0 so a bad UI value cannot poison a patch.
#[inline(always)]
#[allow(clippy::manual_clamp)]
pub fn clamp01(x: f32) -> f32 {
    // `max`/`min` compile to `vmax`/`vmin` (or conditional moves), no jump.
    x.max(0.0).min(1.0)
}

/// Branchless clamp to an arbitrary range. NaN maps to `0.0` first, matching
/// [`clamp01`], rather than turning a numerical fault into a range endpoint.
#[inline(always)]
#[allow(clippy::manual_clamp)]
pub fn clamp(x: f32, low: f32, high: f32) -> f32 {
    // A bit-select, not a branch: all-ones for a NaN input picks 0.0.
    let x = select(mask(x.is_nan()), 0.0, x);
    x.max(low).min(high)
}

/// Cubic soft clip: unity-ish slope near zero, saturating at +/-1.
///
/// It is strictly monotonic over the whole clamped range and has no division.
#[inline(always)]
pub fn soft_clip(x: f32) -> f32 {
    let x = clamp(x, -1.0, 1.0);
    1.5 * x - 0.5 * x * x * x
}

/// Fractional part in `0.0..1.0`, branchless (the FPU rounds toward -inf).
#[inline(always)]
pub fn fract(x: f32) -> f32 {
    x - libm::floorf(x)
}

/// A one-pole smoothing coefficient reaching ~63 % of a step in `tau` seconds.
#[inline(always)]
pub fn one_pole(tau_seconds: f32, rate: f32) -> f32 {
    let tau = tau_seconds.max(1.0 / (rate * 8.0));
    (1.0 - libm::expf(-1.0 / (tau * rate))).clamp(0.0, 1.0)
}

/// TPT (zero-delay feedback) one-pole coefficient from a cutoff in Hz.
#[inline(always)]
pub fn tpt_g(cutoff_hz: f32, rate: f32) -> f32 {
    let fc = cutoff_hz.clamp(5.0, rate * 0.45);
    let g = libm::tanf(PI * fc / rate);
    g / (1.0 + g)
}

/// Exponential parameter mapping `min * (max/min)^t`, with `t` clamped.
#[inline(always)]
pub fn exp_map(t: f32, min: f32, max: f32) -> f32 {
    let t = clamp01(t);
    min * libm::powf(max / min, t)
}

/// `2^x` for control-rate pitch, bend and key-follow mapping.
///
/// This is libm's `exp2f`, called only from `OutputState::derive` at 1 kHz;
/// the 48 kHz path never calls it. The clamp keeps pathological transposes
/// from producing infinities.
pub fn exp2f(x: f32) -> f32 {
    libm::exp2f(clamp(x, -40.0, 40.0))
}

/// 32-bit xorshift noise. Returns a uniform value in `-1.0..1.0`.
#[inline(always)]
pub fn next_noise(state: &mut u32) -> f32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    // Top 24 bits keep the mantissa meaningful; scale to -1..1.
    (((x >> 8) as f32) * (2.0 / 16_777_216.0)) - 1.0
}

/// Quantize an engine sample to the 12-bit DAC code shared by both targets.
///
/// The web stream and the MCP4921 both use this exact function, so the two
/// outputs are bit-identical after conversion. `0.0` maps to mid-scale (2048),
/// which the analog output stage biases to 1.65 V.
#[inline(always)]
pub fn to_dac(sample: f32) -> u16 {
    let s = clamp(sample, -1.0, 1.0);
    (((s * 0.5 + 0.5) * 4096.0) as i32).clamp(0, 4095) as u16
}

/// 12-bit DAC code to the 16-bit left-aligned PCM value used by the web WAV
/// stream. Exact multiples of 16, so both paths carry identical audio.
#[inline(always)]
pub const fn dac_to_i16(dac: u16) -> i16 {
    ((dac as i32 - 2048) * 16) as i16
}

/// 16-bit PCM back to a 12-bit DAC code (for tests and offline renders).
#[inline(always)]
pub fn i16_to_dac(pcm: i16) -> u16 {
    let code = (pcm as i32 / 16) + 2048;
    code.clamp(0, 4095) as u16
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn masks_select_without_branches() {
        assert_eq!(mask(true), u32::MAX);
        assert_eq!(mask(false), 0);
        assert_eq!(mask_lt(1.0, 2.0), u32::MAX);
        assert_eq!(mask_lt(2.0, 1.0), 0);
        assert_eq!(mask_eq_u32(7, 7), u32::MAX);
        assert_eq!(mask_eq_u32(7, 8), 0);
        assert_eq!(select(u32::MAX, 3.5, -2.0), 3.5);
        assert_eq!(select(0, 3.5, -2.0), -2.0);
    }

    #[test]
    fn soft_clip_is_odd_monotonic_and_bounded() {
        assert!((soft_clip(0.0)).abs() < 1e-6);
        assert!((soft_clip(0.5) + soft_clip(-0.5)).abs() < 1e-6);
        let mut previous = f32::NEG_INFINITY;
        for i in -100..=100 {
            let x = i as f32 * 0.05;
            let y = soft_clip(x);
            assert!(y >= previous, "not monotonic at {x}");
            assert!(y.abs() <= 1.0001);
            previous = y;
        }
        assert!((soft_clip(10.0) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn clamp_and_dac_map_nan_to_zero() {
        // A NaN must not reach the DAC or the soft clip: it maps to 0.0 first.
        assert_eq!(clamp(f32::NAN, -1.0, 1.0), 0.0);
        assert_eq!(clamp(f32::NAN, -2.0, 5.0), 0.0);
        assert_eq!(clamp01(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(to_dac(f32::NAN), 2048);
        // Infinities still saturate at the range ends.
        assert_eq!(clamp(f32::INFINITY, -1.0, 1.0), 1.0);
        assert_eq!(clamp(f32::NEG_INFINITY, -1.0, 1.0), -1.0);
    }

    #[test]
    fn fract_wraps_and_exp_map_hits_its_ends() {
        assert!((fract(1.25) - 0.25).abs() < 1e-6);
        assert!((fract(-0.25) - 0.75).abs() < 1e-5);
        assert!((exp_map(0.0, 10.0, 20_000.0) - 10.0).abs() < 1e-3);
        assert!((exp_map(1.0, 10.0, 20_000.0) - 20_000.0).abs() < 0.1);
        assert!((exp_map(2.0, 10.0, 20_000.0) - 20_000.0).abs() < 0.1);
    }

    #[test]
    fn exp2_approx_matches_the_real_thing() {
        for i in -96..=96 {
            let x = i as f32 / 12.0;
            let want = libm::powf(2.0, x);
            let got = exp2f(x);
            assert!(
                (got - want).abs() <= want * 2e-5 + 1e-6,
                "2^{x}: want {want}, got {got}"
            );
        }
    }

    #[test]
    fn noise_is_deterministic_and_bounded() {
        let mut a = 0x1234_5678;
        let mut b = 0x1234_5678;
        for _ in 0..1000 {
            let x = next_noise(&mut a);
            let y = next_noise(&mut b);
            assert_eq!(x, y);
            assert!((-1.0..=1.0).contains(&x));
        }
        assert_ne!(a, 0);
    }

    #[test]
    fn dac_quantization_round_trips() {
        for i in -2048..=2047 {
            let s = i as f32 / 2048.0;
            let code = to_dac(s);
            assert!(code <= 4095);
            assert_eq!(i16_to_dac(dac_to_i16(code)), code);
        }
        assert_eq!(to_dac(0.0), 2048);
        assert_eq!(to_dac(-1.0), 0);
        assert_eq!(to_dac(1.0), 4095);
        assert_eq!(dac_to_i16(2048), 0);
    }

    #[test]
    fn one_pole_and_tpt_stay_in_range() {
        // A one-sample tau gives a coefficient near 0.63.
        let one_sample = one_pole(1.0 / 48_000.0, 48_000.0);
        assert!((one_sample - (1.0 - libm::expf(-1.0))).abs() < 1e-5);
        assert!(one_pole(10.0, 48_000.0) < 0.001);
        assert!(one_pole(0.0, 48_000.0) > 0.0);
        assert!(tpt_g(0.0, 48_000.0) > 0.0);
        assert!(tpt_g(100_000.0, 48_000.0) < 1.0);
    }
}
