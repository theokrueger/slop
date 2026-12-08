//! One monophonic SH-101-style voice: oscillator, ladder filter, VCA and LFO.
//!
//! A voice owns all of its mutable state and reads an immutable
//! [`VoiceParams`] snapshot. The snapshot is rebuilt at the 1 kHz control rate;
//! the 48 kHz path only reads it. That separation is what keeps the inner loop
//! branchless and makes the host simulator and the RP2350 bit-identical.

use super::env::Adsr;
use super::filter::{Ladder, OnePoleHighPass};
use super::lfo::Lfo;
use super::osc::Osc;
use super::{SAMPLE_RATE, clamp, mask, next_noise, one_pole, select, soft_clip, tpt_g};

/// Everything the audio path needs to know about one instrument for one
/// control tick. All values are already in engineering units (Hz, seconds,
/// `0..1`), so the voice never maps a knob itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceParams {
    /// Key or sequencer gate.
    pub gate: bool,
    /// Changes on every new note; a change retriggers the envelope in
    /// GATE+TRIG mode.
    pub trigger: u32,
    /// Target pitch in Hz, including range, tune, transpose and bend.
    pub note_hz: f32,
    /// MIDI note (for key follow).
    pub note_midi: f32,
    /// Portamento time in seconds; 0 means snap.
    pub glide_s: f32,

    /// Pulse width at rest, `0.03..0.5`.
    pub pulse_width: f32,
    /// 0 = manual, 1 = LFO, 2 = envelope.
    pub pwm_mode: u8,
    /// PWM depth, `0..1`.
    pub pwm_depth: f32,
    pub pulse_level: f32,
    pub saw_level: f32,
    pub sub_level: f32,
    pub noise_level: f32,
    /// 0 = 1 oct square, 1 = 2 oct square, 2 = 2 oct narrow pulse.
    pub sub_mode: u8,

    /// Low-pass cutoff in Hz.
    pub cutoff_hz: f32,
    /// `0..1`, self-oscillating at 1.
    pub resonance: f32,
    /// Envelope amount, `0..1`.
    pub env_depth: f32,
    /// Keyboard tracking, `0..1`.
    pub key_follow: f32,
    /// LFO-to-cutoff amount, `0..1`.
    pub lfo_filter: f32,
    /// High-pass cutoff in Hz.
    pub hpf_hz: f32,

    pub attack_s: f32,
    pub decay_s: f32,
    pub sustain: f32,
    pub release_s: f32,
    /// true = ENV, false = GATE.
    pub vca_env: bool,
    /// 0 = GATE+TRIG, 1 = GATE, 2 = LFO.
    pub trig_mode: u8,

    pub lfo_rate: f32,
    pub lfo_wave: u8,
    /// Vibrato depth, `0..1`.
    pub lfo_pitch: f32,

    /// Instrument level, `0..1`.
    pub volume: f32,

    // Derived coefficients, computed at the 1 kHz control rate so the audio
    // ISR never calls libm.  These are the only values `Voice::update` reads.
    /// TPT low-pass coefficient after key-follow and bend.
    pub g0: f32,
    /// TPT high-pass coefficient.
    pub hg: f32,
    /// Ladder feedback, 0..4.
    pub k: f32,
    /// Filter envelope amount.
    pub env_amt: f32,
    /// Filter LFO amount.
    pub lfo_amt: f32,
    /// ADSR per-sample coefficients.
    pub a_coeff: f32,
    pub d_coeff: f32,
    pub r_coeff: f32,
    /// Pitch glide coefficient.
    pub glide_coeff: f32,
    /// Reciprocal of the source-level sum.
    pub mix_norm: f32,
}

impl Default for VoiceParams {
    fn default() -> Self {
        Self {
            gate: false,
            trigger: 0,
            note_hz: 440.0,
            note_midi: 69.0,
            glide_s: 0.0,
            pulse_width: 0.5,
            pwm_mode: 0,
            pwm_depth: 0.0,
            pulse_level: 0.8,
            saw_level: 0.8,
            sub_level: 0.0,
            noise_level: 0.0,
            sub_mode: 0,
            cutoff_hz: 1_000.0,
            resonance: 0.0,
            env_depth: 0.0,
            key_follow: 0.0,
            lfo_filter: 0.0,
            hpf_hz: 20.0,
            attack_s: 0.002,
            decay_s: 0.4,
            sustain: 0.7,
            release_s: 0.3,
            vca_env: true,
            trig_mode: 0,
            lfo_rate: 2.0,
            lfo_wave: 0,
            lfo_pitch: 0.0,
            volume: 0.8,
            g0: tpt_g(1_000.0, SAMPLE_RATE),
            hg: tpt_g(20.0, SAMPLE_RATE),
            k: 0.0,
            env_amt: 0.0,
            lfo_amt: 0.0,
            a_coeff: one_pole(0.002 * 0.25, SAMPLE_RATE),
            d_coeff: one_pole(0.4 * 0.25, SAMPLE_RATE),
            r_coeff: one_pole(0.3 * 0.25, SAMPLE_RATE),
            glide_coeff: 1.0,
            mix_norm: 1.0 / 1.6,
        }
    }
}

/// Mutable state for one voice.
#[derive(Clone, Copy, Debug)]
pub struct Voice {
    osc: Osc,
    filter: Ladder,
    hpf: OnePoleHighPass,
    env: Adsr,
    lfo: Lfo,
    /// Current (glided) frequency in Hz.
    freq: f32,
    /// One-pole coefficient for pitch glide.
    glide_coeff: f32,
    /// Filter coefficients, derived at control rate.
    g0: f32,
    hg: f32,
    k: f32,
    env_amt: f32,
    lfo_amt: f32,
    /// Noise for audio (separate from the LFO's noise stream).
    rng: u32,
    /// Whether `freq` has been initialised to the target.
    primed: bool,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            osc: Osc::default(),
            filter: Ladder::default(),
            hpf: OnePoleHighPass::default(),
            env: Adsr::default(),
            lfo: Lfo::default(),
            freq: 440.0,
            glide_coeff: 1.0,
            g0: 0.1,
            hg: 0.001,
            k: 0.0,
            env_amt: 0.0,
            lfo_amt: 0.0,
            rng: 0x1234_5678,
            primed: false,
        }
    }
}

impl Voice {
    /// Control-rate update: recompute coefficients and advance the envelope's
    /// stage machine. Called at ~1 kHz.
    pub fn update(&mut self, p: &VoiceParams) {
        // Everything here is a copy or a cheap control-rate state machine.
        // All libm (tan/exp) happens in `OutputState::derive`, outside the
        // interrupt-disabled section on the firmware.
        self.g0 = p.g0;
        self.hg = p.hg;
        self.k = p.k;
        self.env_amt = p.env_amt;
        self.lfo_amt = p.lfo_amt;

        self.env
            .set_coeffs(p.a_coeff, p.d_coeff, p.sustain, p.r_coeff);
        self.env.update(p.gate, p.trigger, p.trig_mode);
        self.glide_coeff = p.glide_coeff;

        if !self.primed && p.gate {
            // Prime on the first gated note: silent snapshots must not set the
            // glide origin, or an ON-portamento first note would start from
            // whatever pitch happened to be in the snapshot beforehand.
            self.freq = p.note_hz;
            self.primed = true;
        }
    }

    /// One 48 kHz sample. No branches, no transcendental calls.
    #[inline(always)]
    pub fn sample(&mut self, p: &VoiceParams) -> f32 {
        // LFO and envelope.
        let lfo = self.lfo.tick(p.lfo_rate, p.lfo_wave);
        // The LFO wrap flag is consumed by the next control-rate update.
        self.env.lfo_wrapped |= self.lfo.wrapped;
        self.env.tick();
        let env = self.env.level;
        let gate = self.env.gate_level();

        // Pitch: glide toward the target, plus a linear vibrato around it.
        self.freq += (p.note_hz - self.freq) * self.glide_coeff;
        let vibrato = 1.0 + lfo * p.lfo_pitch * 0.06;
        let inc = (self.freq * vibrato / SAMPLE_RATE).max(0.0);
        self.osc.advance(inc.min(0.45));

        // Pulse width source: manual, LFO or envelope. The envelope is
        // unipolar, so centre it for PWM.
        let pwm_src = select(
            mask(p.pwm_mode == 1),
            lfo,
            select(mask(p.pwm_mode == 2), env * 2.0 - 1.0, 0.0),
        );
        let width = clamp(p.pulse_width + p.pwm_depth * pwm_src * 0.5, 0.03, 0.97);

        let pulse = self.osc.pulse(width);
        let saw = self.osc.saw();
        let sub = self.osc.sub(p.sub_mode);
        let noise = next_noise(&mut self.rng);

        let mixed = p.mix_norm
            * (pulse * p.pulse_level
                + saw * p.saw_level
                + sub * p.sub_level
                + noise * p.noise_level);

        // Filter cutoff modulation: linear in the TPT coefficient, which keeps
        // the sweep smooth without a `tan` per sample.
        let g = clamp(
            self.g0 * (1.0 + self.env_amt * env + self.lfo_amt * lfo),
            1e-4,
            0.995,
        );
        let low = self.filter.process(mixed, g, self.k);
        let high = self.hpf.process(low, self.hg);

        // VCA: envelope or gate. `select` is a bit operation, not a branch.
        let amp = select(mask(p.vca_env), env, gate);
        soft_clip(high * amp * p.volume)
    }

    /// Read-only frequency, for tests and meters.
    pub fn frequency(&self) -> f32 {
        self.freq
    }

    /// Current envelope level, for tests and the simulator meter.
    pub fn envelope(&self) -> f32 {
        self.env.level
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::dsp::{SAMPLE_RATE, to_dac};

    fn render(p: &VoiceParams, seconds: f32) -> std::vec::Vec<f32> {
        let mut voice = Voice::default();
        voice.update(p);
        let n = (seconds * SAMPLE_RATE) as usize;
        let mut out = std::vec::Vec::with_capacity(n);
        for _ in 0..n {
            out.push(voice.sample(p));
        }
        out
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn zero_crossings(x: &[f32]) -> usize {
        x.windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count()
    }

    #[test]
    fn a_basic_saw_voice_makes_sound_and_is_bounded() {
        let p = VoiceParams {
            gate: true,
            cutoff_hz: 8_000.0,
            resonance: 0.3,
            attack_s: 0.001,
            sustain: 1.0,
            ..VoiceParams::default()
        };
        let out = render(&p, 0.5);
        assert!(rms(&out) > 0.05, "rms {}", rms(&out));
        assert!(out.iter().all(|x| x.abs() <= 1.001));

        // 440 Hz-ish saw: about 440 zero crossings per second -> ~220 in 0.5 s.
        let zc = zero_crossings(&out);
        // A bipolar saw crosses zero twice per cycle: ~440 in 0.5 s at 440 Hz.
        assert!((300..=600).contains(&zc), "zero crossings {zc}");
    }

    #[test]
    fn pitch_tracks_the_note() {
        let p = VoiceParams {
            gate: true,
            saw_level: 1.0,
            pulse_level: 0.0,
            sub_level: 0.0,
            noise_level: 0.0,
            cutoff_hz: 12_000.0,
            attack_s: 0.0005,
            sustain: 1.0,
            note_hz: 110.0,
            ..VoiceParams::default()
        };
        let out = render(&p, 1.0);
        let zc = zero_crossings(&out);
        assert!((200..=240).contains(&zc), "110 Hz saw zero crossings {zc}");
    }

    #[test]
    fn the_filter_envelope_changes_brightness() {
        let dark = VoiceParams {
            gate: true,
            cutoff_hz: 200.0,
            env_depth: 0.0,
            attack_s: 0.001,
            sustain: 1.0,
            g0: tpt_g(200.0, SAMPLE_RATE),
            env_amt: 0.0,
            ..VoiceParams::default()
        };

        let mut bright = dark;
        bright.env_depth = 1.0;
        bright.env_amt = 12.0;

        let a = render(&dark, 0.4);
        let b = render(&bright, 0.4);
        assert!(
            rms(&b) > rms(&a) * 1.2,
            "dark {} bright {}",
            rms(&a),
            rms(&b)
        );
    }

    #[test]
    fn release_silences_the_voice() {
        let mut p = VoiceParams {
            gate: true,
            attack_s: 0.001,
            release_s: 0.01,
            sustain: 1.0,
            ..VoiceParams::default()
        };
        let mut voice = Voice::default();
        voice.update(&p);
        for _ in 0..4800 {
            voice.sample(&p);
        }
        p.gate = false;
        voice.update(&p);
        for _ in 0..48_000 {
            voice.sample(&p);
        }
        assert!(voice.envelope() < 0.001);
    }

    #[test]
    fn a_silent_snapshot_does_not_prime_the_glide_origin() {
        let silent = VoiceParams {
            gate: false,
            note_hz: 440.0,
            ..VoiceParams::default()
        };
        let mut voice = Voice::default();
        voice.update(&silent);

        // The first gated note starts at its own pitch, not gliding from the
        // 440 Hz a silent snapshot happened to carry.
        let mut first = VoiceParams {
            gate: true,
            note_hz: 110.0,
            glide_coeff: 0.001,
            ..VoiceParams::default()
        };
        voice.update(&first);
        assert!(
            (voice.frequency() - 110.0).abs() < 1e-3,
            "first gated note started at {}",
            voice.frequency()
        );

        // Once primed, the next note glides instead of snapping.
        first.note_hz = 220.0;
        voice.update(&first);
        voice.sample(&first);
        let freq = voice.frequency();
        assert!(freq > 110.0 && freq < 220.0, "glided to {freq}");
    }

    #[test]
    fn quantization_is_shared_with_the_dac() {
        let p = VoiceParams {
            gate: true,
            ..VoiceParams::default()
        };
        let out = render(&p, 0.01);
        for s in out {
            let code = to_dac(s);
            assert!(code <= 4095);
        }
    }
}
