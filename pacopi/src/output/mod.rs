//! Output state and the shared audio output front-end.
//!
//! [`OutputState`] is the control-rate parameter snapshot handed to the DSP
//! engine: one [`VoiceParams`] per voice plus global/performance fields. It is
//! derived from [`crate::state::State`], never from hardware, so the simulator
//! and the firmware render the same sound.
//!
//! [`Output`] owns the one [`Engine`] and a platform sink. The sink receives the
//! same 12-bit DAC codes on both targets; the simulator left-aligns them into
//! 16-bit PCM for the browser, the firmware shifts them into an MCP4921 frame.
//! That is the whole "identical output" contract.

use crate::dsp::engine::Engine;
use crate::dsp::filter::resonance_feedback;
use crate::dsp::voice::VoiceParams;
use crate::dsp::{MAX_VOICES, SAMPLE_RATE, exp2f, one_pole, tpt_g};
use crate::params::{ParamId, Patch};
use crate::sequence::Step;
use crate::state::State;

#[cfg(any(feature = "rp2350", test))]
mod ring_cursor;
#[cfg(feature = "rp2350")]
pub mod rp2350_output;
#[cfg(feature = "sim")]
pub mod sim_output;

/// Derived parameters for the voice(s), plus performance state for the UI.
/// This is not a sample buffer: it is what the engine is playing *now*.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputState {
    pub voices: [VoiceParams; MAX_VOICES],
    pub master_volume: f32,
    pub selected: usize,
    pub enabled: [bool; MAX_VOICES],
    pub playing: bool,
    /// Current stored step index per track.
    pub step: [u8; MAX_VOICES],
    pub seq_focus: usize,
    pub arp: bool,
    pub hold: bool,
    pub transpose: i8,
    pub key_transpose: i8,
    pub octave: i8,
    pub clock_hz: f32,
    pub bend_x: f32,
    pub bend_y: f32,
    /// The selected patch, for the UI.
    pub patch: Patch,
    /// Note per instrument, or [`Step::REST`].
    pub active_notes: [u8; MAX_VOICES],
}

impl Default for OutputState {
    fn default() -> Self {
        Self {
            voices: [VoiceParams::default(); MAX_VOICES],
            master_volume: 0.8,
            selected: 0,
            enabled: [false; MAX_VOICES],
            playing: false,
            step: [0; MAX_VOICES],
            seq_focus: 0,
            arp: false,
            hold: false,
            transpose: 0,
            key_transpose: 0,
            octave: 0,
            clock_hz: 1.0,
            bend_x: 0.0,
            bend_y: 0.0,
            patch: Patch::default(),
            active_notes: [Step::REST; MAX_VOICES],
        }
    }
}

impl OutputState {
    /// Map the machine state onto the engine's engineering units.
    pub fn derive(state: &State) -> Self {
        let bend_lfo = state.panel.switches.is_on(crate::input::SwitchId::BendLfo);
        let lfo_boost = if bend_lfo { 0.35 } else { 0.0 };
        let voices = core::array::from_fn(|i| {
            let patch = &state.bank.patches[i];
            let decision = state.decisions[i];

            let sounding = decision.note != Step::REST;
            let gate = decision.gate && sounding;
            // Keep the last real note through release. Substituting A4 here
            // would retune the audible tail and disturb ON-portamento history.
            let pitch_note = if sounding {
                decision.note
            } else {
                decision.last_note
            };
            let has_pitch = pitch_note != Step::REST;

            // The VCO range pot is continuous: 0 semitones is 16', 12 is 8',
            // 24 is 4' and 36 is 2'. At 8' the lowest C therefore sounds middle
            // C, as on the original.
            let range_semitones = patch.mapped(ParamId::VcoRange);
            let tune_semitones = patch.mapped(ParamId::VcoTune) / 100.0;
            let bend_semitones = state.bend_x * patch.mapped(ParamId::BendVco) * 12.0;
            let semitones = if has_pitch {
                (pitch_note as f32 - 69.0)
                    + range_semitones
                    + f32::from(state.transpose) * 12.0
                    + f32::from(state.octave) * 12.0
                    + f32::from(state.key_transpose)
                    + tune_semitones
                    + bend_semitones
            } else {
                0.0
            };
            let note_hz = if has_pitch {
                440.0 * exp2f(semitones / 12.0)
            } else {
                440.0
            };
            let note_midi = if has_pitch {
                pitch_note as f32
                    + range_semitones
                    + f32::from(state.transpose) * 12.0
                    + f32::from(state.octave) * 12.0
                    + f32::from(state.key_transpose)
                    + tune_semitones
            } else {
                60.0
            };

            let porta = patch.mapped(ParamId::Portamento);
            let glide_s = match patch.detent(ParamId::PortaMode) {
                1 => 0.0, // OFF
                2 => porta,
                _ => {
                    if decision.legato {
                        porta
                    } else {
                        0.0
                    }
                }
            };

            let cutoff_hz = (patch.mapped(ParamId::Cutoff)
                * exp2f(state.bend_y * patch.mapped(ParamId::BendVcf) * 4.0))
            .clamp(10.0, 20_000.0);
            let key_follow = patch.mapped(ParamId::KeyFollow);
            let key_octaves = key_follow * (note_midi - 60.0) / 12.0;
            let tracked_cutoff = (cutoff_hz * exp2f(key_octaves)).clamp(10.0, 20_000.0);
            let resonance = patch.mapped(ParamId::Resonance);
            let env_depth = patch.mapped(ParamId::EnvDepth);
            let lfo_filter = (patch.mapped(ParamId::ModDepth) + lfo_boost).min(1.0);
            let hpf_hz = patch.mapped(ParamId::Hpf);

            let pulse_level = patch.mapped(ParamId::PulseLevel);
            let saw_level = patch.mapped(ParamId::SawLevel);
            let sub_level = patch.mapped(ParamId::SubLevel);
            let noise_level = patch.mapped(ParamId::NoiseLevel);
            let levels = pulse_level + saw_level + sub_level + noise_level;

            let attack_s = patch.mapped(ParamId::Attack);
            let decay_s = patch.mapped(ParamId::Decay);
            let release_s = patch.mapped(ParamId::Release);
            let glide_coeff = if glide_s <= 1e-5 {
                1.0
            } else {
                one_pole(glide_s * 0.25, SAMPLE_RATE)
            };

            VoiceParams {
                gate,
                trigger: decision.trigger,
                note_hz,
                note_midi,
                glide_s,
                pulse_width: patch.mapped(ParamId::PulseWidth),
                pwm_mode: patch.detent(ParamId::PwmMode) as u8,
                pwm_depth: patch.mapped(ParamId::PwmDepth),
                pulse_level,
                saw_level,
                sub_level,
                noise_level,
                sub_mode: patch.detent(ParamId::SubWave) as u8,
                cutoff_hz,
                resonance,
                env_depth,
                key_follow,
                lfo_filter,
                hpf_hz,
                attack_s,
                decay_s,
                sustain: patch.mapped(ParamId::Sustain),
                release_s,
                vca_env: patch.detent(ParamId::VcaMode) == 0,
                trig_mode: patch.detent(ParamId::EnvTrig) as u8,
                lfo_rate: patch.mapped(ParamId::LfoRate).clamp(0.1, 30.0),
                lfo_wave: patch.detent(ParamId::LfoWave) as u8,
                lfo_pitch: (patch.mapped(ParamId::LfoPitch) + lfo_boost).min(1.0),
                volume: patch.mapped(ParamId::Volume),
                g0: tpt_g(tracked_cutoff, SAMPLE_RATE),
                hg: tpt_g(hpf_hz, SAMPLE_RATE),
                k: resonance_feedback(resonance),
                env_amt: env_depth * 12.0,
                lfo_amt: lfo_filter * 2.0,
                a_coeff: one_pole(attack_s.max(0.0005) * 0.25, SAMPLE_RATE),
                d_coeff: one_pole(decay_s.max(0.0005) * 0.25, SAMPLE_RATE),
                r_coeff: one_pole(release_s.max(0.0005) * 0.25, SAMPLE_RATE),
                glide_coeff,
                mix_norm: 1.0 / levels.max(1.0),
            }
        });

        Self {
            voices,
            master_volume: state.bank.global.master_volume,
            selected: state.selected,
            enabled: state.enabled,
            playing: state.sequencer.playing,
            step: state.sequencer.steps,
            seq_focus: state.sequencer.focus,
            arp: state
                .panel
                .switches
                .is_on(crate::input::SwitchId::ArpEnabled),
            hold: state.panel.switches.is_on(crate::input::SwitchId::Hold),
            transpose: state.transpose,
            key_transpose: state.key_transpose,
            octave: state.octave,
            clock_hz: state.clock_hz(),
            bend_x: state.bend_x,
            bend_y: state.bend_y,
            patch: state.bank.patches[state.selected],
            active_notes: state.decisions.map(|decision| decision.note),
        }
    }

    /// Frequency of one voice, `0` when silent.
    pub fn frequency_hz(&self, voice: usize) -> f32 {
        let v = &self.voices[voice];
        if v.gate { v.note_hz } else { 0.0 }
    }

    /// Number of open gates.
    pub fn active_voices(&self) -> usize {
        self.voices.iter().filter(|v| v.gate).count()
    }
}

/// MIDI note to hertz, A4 (69) = 440 Hz. Kept as a small public helper for the
/// UI and tests; the audio path uses the precomputed `note_hz`.
pub fn midi_to_hz(midi: u8) -> f32 {
    440.0 * exp2f((f32::from(midi) - 69.0) / 12.0)
}

/// Sink for rendered audio: one implementation per target.
///
/// `write_block` receives 12-bit DAC codes produced by the shared engine. A
/// backend must not block indefinitely; the audio thread calls this once per
/// block, and the control loop must keep running.
pub trait PacopiOutput {
    /// A new parameter snapshot was applied.
    fn apply(&mut self, state: &OutputState);

    /// Consume a block of 12-bit codes (`0..=4095`, silence at 2048).
    fn write_block(&mut self, codes: &[u16]);
}

/// Generic output front-end: owns the engine, the snapshot and the backend.
pub struct Output<O: PacopiOutput> {
    backend: O,
    engine: Engine,
    state: OutputState,
}

impl<O: PacopiOutput> Output<O> {
    pub fn new(backend: O) -> Self {
        Self {
            backend,
            engine: Engine::new(),
            state: OutputState::default(),
        }
    }

    pub fn backend(&self) -> &O {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut O {
        &mut self.backend
    }

    pub fn state(&self) -> &OutputState {
        &self.state
    }

    /// Apply a new control-rate snapshot and forward it to the backend.
    pub fn apply(&mut self, state: OutputState) {
        self.state = state;
        self.engine.set_master(state.master_volume);
        for (i, &voice) in state.voices.iter().enumerate() {
            self.engine.set_voice(i, voice);
        }
        self.backend.apply(&state);
    }

    /// Render `frames` samples into `codes` and hand them to the backend.
    pub fn render(&mut self, codes: &mut [u16]) {
        self.engine.render_dac(codes);
        self.backend.write_block(codes);
    }

    /// Render and push exactly `frames` samples, in bounded chunks.
    pub fn render_frames(&mut self, frames: usize) {
        let mut buffer = [2048u16; 256];
        let mut left = frames;
        while left > 0 {
            let n = left.min(buffer.len());
            self.render(&mut buffer[..n]);
            left -= n;
        }
    }
}

#[cfg(feature = "sim")]
pub type PlatformOutput = sim_output::SimOutput;

#[cfg(feature = "rp2350")]
pub type PlatformOutput = rp2350_output::Rp2350Output;

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    extern crate std;

    use super::*;
    use crate::bank::Bank;
    use crate::input::{ButtonId, PanelState, SwitchId};
    use crate::params::ParamId;
    use crate::state::State;
    use std::vec::Vec;

    #[derive(Default)]
    struct Capture {
        applied: usize,
        codes: Vec<u16>,
    }

    impl PacopiOutput for Capture {
        fn apply(&mut self, _state: &OutputState) {
            self.applied += 1;
        }
        fn write_block(&mut self, codes: &[u16]) {
            self.codes.extend_from_slice(codes);
        }
    }

    fn state_with_key(key: usize) -> State {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        panel
            .buttons
            .set_pressed(ButtonId::from_index(key).unwrap(), true);
        state.tick(panel, 0.001);
        state
    }

    #[test]
    fn midi_to_hz_matches_concert_pitch() {
        assert!((midi_to_hz(69) - 440.0).abs() < 1e-3);
        assert!((midi_to_hz(81) - 880.0).abs() < 1e-2);
        assert!((midi_to_hz(57) - 220.0).abs() < 1e-2);
        assert!((midi_to_hz(41) - 87.31).abs() < 0.01, "F2");
        assert!((midi_to_hz(72) - 523.25).abs() < 0.01, "C5");
    }

    #[test]
    fn a_resting_panel_derives_silence() {
        let state = State::with_bank(Bank::factory());
        let out = OutputState::derive(&state);
        assert!(!out.playing);
        assert_eq!(out.active_voices(), 0);
        assert!(out.voices.iter().all(|v| !v.gate));
        assert_eq!(out.active_notes, [Step::REST; MAX_VOICES]);
        assert_eq!(out.selected, 0);
        assert_eq!(out.patch, state.bank.patches[0]);
    }

    #[test]
    fn a_key_plays_the_selected_instrument_at_the_selected_foot() {
        let state = state_with_key(0); // F2
        let out = OutputState::derive(&state);
        assert!(out.voices[0].gate);
        // Factory bass starts at 16', which sounds the written note.
        assert!((out.voices[0].note_hz - midi_to_hz(41)).abs() < 0.1);
        assert!((out.frequency_hz(0) - midi_to_hz(41)).abs() < 0.1);
        assert_eq!(
            out.voices[0].volume,
            state.bank.patches[0].mapped(ParamId::Volume)
        );
    }

    #[test]
    fn release_retains_the_last_note_pitch_and_key_follow() {
        let mut state = state_with_key(0);
        let held = OutputState::derive(&state);
        let expected_hz = held.voices[0].note_hz;
        let expected_cutoff = held.voices[0].g0;

        state.tick(PanelState::new(), 0.001);
        let released = OutputState::derive(&state);
        assert!(!released.voices[0].gate);
        assert_eq!(released.active_notes[0], Step::REST);
        assert_eq!(released.voices[0].note_hz, expected_hz);
        assert_eq!(released.voices[0].note_midi, 41.0);
        assert_eq!(released.voices[0].g0, expected_cutoff);
    }

    #[test]
    fn transpose_octave_and_range_move_the_pitch() {
        let mut state = state_with_key(0);
        // 8' is one octave above 16'.
        state.bank.patches[0].set(ParamId::VcoRange, 1.0 / 3.0);
        let out = OutputState::derive(&state);
        assert!((out.voices[0].note_hz - midi_to_hz(53)).abs() < 0.1);

        state.transpose = 1; // H
        let out = OutputState::derive(&state);
        assert!((out.voices[0].note_hz - midi_to_hz(65)).abs() < 0.1);

        state.octave = 1;
        let out = OutputState::derive(&state);
        assert!((out.voices[0].note_hz - midi_to_hz(77)).abs() < 0.1);
    }

    #[test]
    fn tune_and_bend_are_in_cents_and_semitones() {
        let mut state = state_with_key(0);
        state.bank.patches[0].set(ParamId::VcoTune, 1.0); // +50 cents
        let tuned = OutputState::derive(&state).voices[0].note_hz;
        assert!((tuned - midi_to_hz(41) * exp2f(0.5 / 12.0)).abs() < 0.1);

        state.bank.patches[0].set(ParamId::VcoTune, 0.5);
        state.bank.patches[0].set(ParamId::BendVco, 1.0);
        state.bend_x = 1.0;
        let bent = OutputState::derive(&state).voices[0].note_hz;
        assert!((bent - midi_to_hz(53)).abs() < 0.1, "one octave bend");
    }

    #[test]
    fn every_patch_parameter_reaches_its_voice_field() {
        let mut state = state_with_key(0);
        {
            let p = &mut state.bank.patches[0];
            p.set(ParamId::PulseWidth, 0.2);
            p.set(ParamId::PwmMode, 0.5);
            p.set(ParamId::PwmDepth, 0.6);
            p.set(ParamId::PulseLevel, 0.7);
            p.set(ParamId::SawLevel, 0.4);
            p.set(ParamId::SubLevel, 0.3);
            p.set(ParamId::NoiseLevel, 0.1);
            p.set(ParamId::SubWave, 1.0);
            p.set(ParamId::Resonance, 0.8);
            p.set(ParamId::EnvDepth, 0.9);
            p.set(ParamId::KeyFollow, 0.2);
            p.set(ParamId::ModDepth, 0.3);
            p.set(ParamId::Hpf, 0.4);
            p.set(ParamId::Attack, 0.1);
            p.set(ParamId::Decay, 0.2);
            p.set(ParamId::Sustain, 0.3);
            p.set(ParamId::Release, 0.4);
            p.set(ParamId::VcaMode, 1.0);
            p.set(ParamId::EnvTrig, 0.5);
            p.set(ParamId::LfoRate, 0.7);
            p.set(ParamId::LfoWave, 1.0);
            p.set(ParamId::LfoPitch, 0.4);
            p.set(ParamId::Volume, 0.6);
        }
        let p = state.bank.patches[0];

        let v = OutputState::derive(&state).voices[0];
        assert!((v.pulse_width - p.mapped(ParamId::PulseWidth)).abs() < 1e-6);
        assert_eq!(v.pwm_mode, 1);
        assert!((v.pwm_depth - 0.6).abs() < 1e-6);
        assert!((v.pulse_level - 0.7).abs() < 1e-6);
        assert!((v.saw_level - 0.4).abs() < 1e-6);
        assert!((v.sub_level - 0.3).abs() < 1e-6);
        assert!((v.noise_level - 0.1).abs() < 1e-6);
        assert_eq!(v.sub_mode, 2);
        assert!((v.resonance - 0.8).abs() < 1e-6);
        assert!((v.env_depth - 0.9).abs() < 1e-6);
        assert!((v.key_follow - 0.2).abs() < 1e-6);
        assert!((v.lfo_filter - 0.3).abs() < 1e-6);
        assert!((v.hpf_hz - p.mapped(ParamId::Hpf)).abs() < 1e-3);
        assert!((v.attack_s - p.mapped(ParamId::Attack)).abs() < 1e-6);
        assert!((v.sustain - 0.3).abs() < 1e-6);
        assert!(!v.vca_env);
        assert_eq!(v.trig_mode, 1);
        let expected_lfo = p.mapped(ParamId::LfoRate).clamp(0.1, 30.0);
        assert!((v.lfo_rate - expected_lfo).abs() < 1e-3);
        assert_eq!(v.lfo_wave, 2);
        assert!((v.lfo_pitch - 0.4).abs() < 1e-6);
        assert!((v.volume - 0.6).abs() < 1e-6);
    }

    #[test]
    fn bend_lfo_boosts_the_coefficient_used_for_filter_modulation() {
        let mut state = state_with_key(0);
        state.bank.patches[0].set(ParamId::ModDepth, 0.0);
        let unboosted = OutputState::derive(&state).voices[0];
        assert_eq!(unboosted.lfo_amt, 0.0);

        let mut panel = state.panel;
        panel.switches.set_on(SwitchId::BendLfo, true);
        state.update(panel);
        let boosted = OutputState::derive(&state).voices[0];
        assert_eq!(boosted.lfo_filter, 0.35);
        assert_eq!(boosted.lfo_amt, 0.70);

        state.bank.patches[0].set(ParamId::ModDepth, 0.8);
        let saturated = OutputState::derive(&state).voices[0];
        assert_eq!(saturated.lfo_filter, 1.0);
        assert_eq!(saturated.lfo_amt, 2.0);
    }

    #[test]
    fn portamento_modes_decide_glide() {
        let mut state = State::with_bank(Bank::factory());
        state.bank.patches[0].set_mapped(ParamId::Portamento, 0.5);
        state.bank.patches[0].set(ParamId::PortaMode, 1.0); // ON
        let v = OutputState::derive(&state).voices[0];
        assert!((v.glide_s - 0.5).abs() < 1e-4);

        state.bank.patches[0].set(ParamId::PortaMode, 0.5); // OFF
        assert_eq!(OutputState::derive(&state).voices[0].glide_s, 0.0);
    }

    #[test]
    fn the_output_front_end_caches_applies_and_renders() {
        let mut output = Output::new(Capture::default());
        let state = state_with_key(0);
        output.apply(OutputState::derive(&state));
        assert_eq!(output.backend().applied, 1);
        assert_eq!(output.state().active_voices(), 1);

        let mut codes = [0u16; 512];
        output.render(&mut codes);
        assert_eq!(output.backend().codes.len(), 512);
        assert!(codes.iter().any(|c| *c != 2048), "should not be silent");
        assert!(codes.iter().all(|c| *c <= 4095));
    }

    #[test]
    fn arp_and_hold_are_reported() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        panel.switches.set_on(SwitchId::ArpEnabled, true);
        panel.switches.set_on(SwitchId::Hold, true);
        state.tick(panel, 0.001);
        let out = OutputState::derive(&state);
        assert!(out.arp);
        assert!(out.hold);
    }
}
