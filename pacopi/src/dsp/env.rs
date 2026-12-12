//! ADSR envelope with branchless per-sample smoothing.
//!
//! Stage changes and coefficient selection happen at the 1 kHz control rate
//! ([`Adsr::update`]); the 48 kHz path ([`Adsr::tick`]) smooths the ADSR and
//! VCA gate targets separately. That is the same structure an analog ADSR
//! has — a target voltage and an RC time constant — and it avoids per-sample
//! switches while still giving the classic exponential attack/decay/release shape.

use super::{SAMPLE_RATE, clamp01, one_pole};

/// Backward-Euler smoothing coefficient for a 1.5 ms gate time constant.
const GATE_COEFF: f32 = 1.0 / (1.0 + 0.0015 * SAMPLE_RATE);

/// Envelope segment, used for control-rate logic only.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Stage {
    #[default]
    Idle,
    Attack,
    Decay,
    Sustain,
    Release,
}

/// One ADSR.
#[derive(Clone, Copy, Debug)]
pub struct Adsr {
    /// Current level, `0.0..=1.2` (attack overshoots slightly to reach 1.0).
    pub level: f32,
    /// Smoothed gate, `0.0..=1.0`, used by the VCA's GATE mode.
    pub gate: f32,
    /// Current target level.
    target: f32,
    /// Current per-sample smoothing coefficient.
    coeff: f32,
    /// Gate as last seen at control rate, `0.0` or `1.0`.
    gate_target: f32,
    stage: Stage,
    /// Coefficients derived from the four knobs.
    a_coeff: f32,
    d_coeff: f32,
    r_coeff: f32,
    sustain: f32,
    /// Last trigger id, so a retrigger while legato can restart the attack.
    last_trigger: u32,
    /// LFO wrap flag, set by the voice's LFO.
    pub lfo_wrapped: bool,
}

impl Default for Adsr {
    fn default() -> Self {
        let mut env = Self {
            level: 0.0,
            gate: 0.0,
            target: 0.0,
            coeff: 0.0,
            gate_target: 0.0,
            stage: Stage::Idle,
            a_coeff: 1.0,
            d_coeff: 0.001,
            r_coeff: 0.001,
            sustain: 0.7,
            last_trigger: 0,
            lfo_wrapped: false,
        };
        env.set_times(0.002, 0.4, 0.7, 0.3);
        env
    }
}

impl Adsr {
    /// Set precomputed per-sample coefficients. This is the path the engine
    /// uses, so no libm runs inside the audio critical section.
    pub fn set_coeffs(&mut self, a_coeff: f32, d_coeff: f32, sustain: f32, r_coeff: f32) {
        self.a_coeff = a_coeff.max(1e-5);
        self.d_coeff = d_coeff.max(1e-5);
        self.r_coeff = r_coeff.max(1e-5);
        self.sustain = clamp01(sustain);
        // The sustain knob must be live during both sustain *and* decay: a
        // decay that keeps the old target would never reach the new level, so
        // the envelope would stay stuck in `Stage::Decay` at the old sustain.
        if matches!(self.stage, Stage::Decay | Stage::Sustain) {
            self.target = self.sustain;
        }
    }

    /// Recompute coefficients from the panel values (seconds / level).
    pub fn set_times(&mut self, attack: f32, decay: f32, sustain: f32, release: f32) {
        // `one_pole` takes a time constant; a 4x shorter tau makes the segment
        // visually complete in roughly the knob's stated time.
        self.a_coeff = one_pole((attack.max(0.0005)) * 0.25, SAMPLE_RATE);
        self.d_coeff = one_pole((decay.max(0.0005)) * 0.25, SAMPLE_RATE);
        self.r_coeff = one_pole((release.max(0.0005)) * 0.25, SAMPLE_RATE);
        self.sustain = clamp01(sustain);
        // While sustaining *or decaying*, follow the knob immediately.
        if matches!(self.stage, Stage::Decay | Stage::Sustain) {
            self.target = self.sustain;
        }
    }

    /// Control-rate update. `gate` is the current key/sequencer gate, `trigger`
    /// changes on a new note, `mode` is 0 = GATE+TRIG, 1 = GATE, 2 = LFO.
    pub fn update(&mut self, gate: bool, trigger: u32, mode: u8) {
        let retrigger = trigger != self.last_trigger;
        self.last_trigger = trigger;

        // A new gate always starts the attack. In GATE+TRIG a new note while
        // legato also restarts it; in GATE it does not.
        let gate_was_on = self.gate_target != 0.0;
        let start = (!gate_was_on && gate)
            || (gate && retrigger && mode == 0)
            || (gate && mode == 2 && self.lfo_wrapped);
        self.lfo_wrapped = false;

        if start {
            self.stage = Stage::Attack;
            self.target = 1.2;
            self.coeff = self.a_coeff.max(1e-5);
        }

        if !gate && gate_was_on {
            self.stage = Stage::Release;
            self.target = 0.0;
            self.coeff = self.r_coeff.max(1e-5);
        }
        self.gate_target = if gate { 1.0 } else { 0.0 };

        // Stage transitions are checked at 1 kHz; the audio path only sees a
        // target and a coefficient.
        match self.stage {
            Stage::Attack if self.level >= 1.0 => {
                self.stage = Stage::Decay;
                self.target = self.sustain;
                self.coeff = self.d_coeff.max(1e-5);
            }
            Stage::Decay if (self.level - self.sustain).abs() < 0.002 => {
                self.stage = Stage::Sustain;
                self.target = self.sustain;
                self.coeff = self.d_coeff.max(1e-5);
            }
            Stage::Release if self.level < 0.0005 => {
                self.stage = Stage::Idle;
                self.level = 0.0;
                self.target = 0.0;
                self.coeff = 0.0;
            }
            Stage::Sustain => {
                self.target = self.sustain;
            }
            _ => {}
        }
    }

    /// One 48 kHz sample. Branchless.
    #[inline(always)]
    pub fn tick(&mut self) {
        self.level += (self.target - self.level) * self.coeff;
        self.gate += (self.gate_target - self.gate) * GATE_COEFF;
    }

    /// The current gate value, `0.0..=1.0`.
    #[inline(always)]
    pub fn gate_level(&self) -> f32 {
        self.gate
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn run(env: &mut Adsr, gate: bool, mode: u8, samples: usize) -> f32 {
        let mut peak = 0.0f32;
        for _ in 0..samples {
            env.update(gate, 0, mode);
            env.tick();
            peak = peak.max(env.level);
        }
        peak
    }

    /// Run and return the final level, without the peak tracking above.
    fn settle(env: &mut Adsr, gate: bool, mode: u8, samples: usize) -> f32 {
        for _ in 0..samples {
            env.update(gate, 0, mode);
            env.tick();
        }
        env.level
    }

    #[test]
    fn attack_reaches_full_then_decays_to_sustain() {
        let mut env = Adsr::default();
        env.set_times(0.01, 0.02, 0.5, 0.1);
        // 10 ms attack, then leave it for a while.
        let peak = run(&mut env, true, 0, 480);
        assert!(peak > 0.9, "peak {peak}");
        let sustain = settle(&mut env, true, 0, 48_000);
        assert!((sustain - 0.5).abs() < 0.02, "sustain {sustain}");
    }

    #[test]
    fn release_falls_to_zero_and_idles() {
        let mut env = Adsr::default();
        env.set_times(0.001, 0.01, 1.0, 0.005);
        run(&mut env, true, 0, 4800);
        assert!(env.level > 0.9);
        let after = settle(&mut env, false, 0, 48_000);
        assert!(after < 0.001, "after release {after}");
        assert_eq!(env.stage, Stage::Idle);
    }

    #[test]
    fn gate_smooths_at_audio_rate_between_control_updates() {
        use crate::dsp::CONTROL_RATE;

        let mut env = Adsr::default();
        let block_samples = (SAMPLE_RATE / CONTROL_RATE) as usize;
        for gate in [true, false] {
            let remaining = |level: f32| if gate { 1.0 - level } else { level };
            for block in 0..4 {
                let before = env.gate_level();
                env.update(gate, 0, 1);
                assert_eq!(env.gate_level(), before, "update must not step the gate");

                for sample in 0..block_samples {
                    let before = remaining(env.gate_level());
                    env.tick();
                    let step = before - remaining(env.gate_level());
                    assert!(step > 0.0 && step < 0.03, "gate {gate}: step {step}");
                    if block == 0 && sample == 0 {
                        assert!(step > 0.005, "gate {gate}: first step {step}");
                    }
                }
                let left = remaining(env.gate_level());
                if block == 2 {
                    assert!(left > 0.1, "gate {gate}: too fast, {left} left at 3 ms");
                } else if block == 3 {
                    assert!(left < 0.1, "gate {gate}: too slow, {left} left at 4 ms");
                }
            }
        }
    }

    #[test]
    fn gate_mode_does_not_retrigger_legato() {
        let mut env = Adsr::default();
        env.set_times(0.05, 0.05, 0.5, 0.05);
        run(&mut env, true, 1, 24_000);
        let before = env.level;
        // New trigger while the gate is still open: GATE ignores it.
        for _ in 0..100 {
            env.update(true, 7, 1);
            env.tick();
        }
        assert!((env.level - before).abs() < 0.05);
    }

    #[test]
    fn gate_plus_trigger_restarts_the_attack() {
        let mut env = Adsr::default();
        env.set_times(0.05, 0.05, 0.5, 0.05);
        run(&mut env, true, 0, 48_000);
        let before = env.level;
        env.update(true, 3, 0);
        env.tick();
        // Target jumps back to 1.2, so the next samples rise.
        assert!(env.level >= before);
    }

    #[test]
    fn sustain_knob_is_followed_during_decay() {
        let mut env = Adsr::default();
        env.set_times(0.001, 0.2, 0.8, 0.05);
        // Attack, then spend enough time in decay that the level is still
        // well above the sustain it is heading for.
        run(&mut env, true, 0, 2_000);
        assert_eq!(env.stage, Stage::Decay);

        // Turn sustain down while the key is still held. The decay target has
        // to follow, otherwise the envelope never reaches the new level nor
        // `Stage::Sustain`.
        for _ in 0..48_000 {
            env.set_coeffs(env.a_coeff, env.d_coeff, 0.2, env.r_coeff);
            env.update(true, 0, 0);
            env.tick();
        }
        assert_eq!(env.stage, Stage::Sustain);
        assert!(
            (env.level - 0.2).abs() < 0.01,
            "level {} should follow the new sustain",
            env.level
        );
    }

    #[test]
    fn zero_attack_is_fast() {
        let mut env = Adsr::default();
        env.set_times(0.0, 0.1, 1.0, 0.1);
        let level = run(&mut env, true, 0, 8);
        assert!(level > 0.5, "level after 8 samples {level}");
    }
}
