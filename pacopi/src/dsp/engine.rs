//! The single-voice engine and its shared output stage.
//!
//! Both targets run exactly this code: the host simulator calls [`Engine::render`]
//! and writes the samples to a WAV stream, the firmware calls it and writes the
//! same 12-bit codes to the MCP4921. There is no target-specific DSP.

use super::filter::DcBlocker;
use super::voice::{Voice, VoiceParams};
use super::{MAX_VOICES, clamp01, soft_clip, to_dac};

/// One monophonic instrument plus the master output stage.
#[derive(Clone, Copy, Debug)]
pub struct Engine {
    voices: [Voice; MAX_VOICES],
    params: [VoiceParams; MAX_VOICES],
    master: f32,
    master_target: f32,
    /// Whether `set_master` has run; the first call snaps instead of gliding.
    master_set: bool,
    dc: DcBlocker,
    /// Voices are summed with this gain before the limiter. There is one
    /// voice, and the voice's own output is already soft-clipped, so the sum
    /// can use the full scale; a sub-unity value would only throw away DAC
    /// resolution.
    voice_gain: f32,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Self {
            voices: [Voice::default(); MAX_VOICES],
            params: [VoiceParams::default(); MAX_VOICES],
            master: 0.8,
            master_target: 0.8,
            master_set: false,
            dc: DcBlocker::default(),
            voice_gain: 1.0,
        }
    }

    /// Set the master volume, `0..1`. Smoothed in [`render`](Self::render),
    /// except for the first call, which is the startup value and applies at
    /// once so a requested zero is silent from the first sample.
    pub fn set_master(&mut self, volume: f32) {
        let volume = clamp01(volume);
        self.master_target = volume;
        if !self.master_set {
            self.master = volume;
            self.master_set = true;
        }
    }

    /// Push a control-rate snapshot to one voice.
    pub fn set_voice(&mut self, index: usize, params: VoiceParams) {
        if let Some(slot) = self.params.get_mut(index) {
            *slot = params;
            self.voices[index].update(&params);
        }
    }

    /// The parameters last applied to a voice, for tests and metering.
    pub fn params(&self, index: usize) -> &VoiceParams {
        &self.params[index]
    }

    /// Render one block of mono samples in `-1.0..=1.0`.
    ///
    /// The inner loop has no branches: the voice always runs, the master gain
    /// is smoothed with a multiply-accumulate, and the final stage is a soft
    /// clip plus a DC blocker.
    pub fn render(&mut self, out: &mut [f32]) {
        for sample in out.iter_mut() {
            *sample = self.next_sample();
        }
    }

    /// Render straight to 12-bit DAC codes. This is the exact stream the
    /// firmware sends to the MCP4921 and the simulator sends (left-aligned) to
    /// the browser, so the two are bit-identical.
    pub fn render_dac(&mut self, out: &mut [u16]) {
        for code in out.iter_mut() {
            *code = to_dac(self.next_sample());
        }
    }

    /// One mixed, master-smoothed, DC-blocked sample.
    ///
    /// This is the single source of truth for both output paths; keeping the
    /// float and DAC loops as thin wrappers prevents them from drifting.
    #[inline(always)]
    fn next_sample(&mut self) -> f32 {
        let mut mix = 0.0;
        // Fixed-size loop over fields; the compiler unrolls it.
        for i in 0..MAX_VOICES {
            mix += self.voices[i].sample(&self.params[i]);
        }
        self.master += (self.master_target - self.master) * 0.002;
        let y = soft_clip(mix * self.voice_gain) * self.master;
        self.dc.process(y)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::dsp::voice::VoiceParams;
    use crate::dsp::{SAMPLE_RATE, dac_to_i16};

    fn sounding(note_hz: f32) -> VoiceParams {
        VoiceParams {
            gate: true,
            note_hz,
            attack_s: 0.001,
            sustain: 1.0,
            cutoff_hz: 8_000.0,
            volume: 0.8,
            ..VoiceParams::default()
        }
    }

    #[test]
    fn one_voice_makes_audio() {
        let mut engine = Engine::new();
        engine.set_voice(0, sounding(220.0));
        let mut out = [0.0f32; 4800];
        engine.render(&mut out);
        let peak = out.iter().fold(0.0f32, |a, b| a.max(b.abs()));
        assert!(peak > 0.05, "peak {peak}");
        assert!(peak <= 1.001, "peak {peak}");
    }

    #[test]
    fn all_voices_sum_without_clipping() {
        let mut engine = Engine::new();
        for i in 0..MAX_VOICES {
            let mut p = sounding(110.0 * (i as f32 + 1.0));
            p.volume = 1.0;
            p.saw_level = 1.0;
            p.pulse_level = 1.0;
            p.sub_level = 1.0;
            p.noise_level = 1.0;
            engine.set_voice(i, p);
        }
        let mut out = [0.0f32; 48_000];
        engine.render(&mut out);
        assert!(out.iter().all(|x| x.abs() <= 1.001));
        let rms = (out.iter().map(|x| x * x).sum::<f32>() / out.len() as f32).sqrt();
        assert!(rms > 0.05);
    }

    #[test]
    fn silence_in_silence_out() {
        let mut engine = Engine::new();
        let mut out = [1.0f32; 4800];
        engine.render(&mut out);
        assert!(out.iter().all(|x| x.abs() < 0.01));
    }

    #[test]
    fn dac_and_float_paths_are_identical() {
        let mut a = Engine::new();
        let mut b = Engine::new();
        for i in 0..MAX_VOICES {
            a.set_voice(i, sounding(220.0 + i as f32 * 55.0));
            b.set_voice(i, sounding(220.0 + i as f32 * 55.0));
        }
        let mut floats = [0.0f32; 1024];
        let mut codes = [0u16; 1024];
        a.render(&mut floats);
        b.render_dac(&mut codes);
        for (f, c) in floats.iter().zip(codes.iter()) {
            assert_eq!(to_dac(*f), *c);
            assert_eq!(dac_to_i16(*c) % 16, 0);
        }
    }

    #[test]
    fn deterministic_across_runs() {
        let mut a = Engine::new();
        let mut b = Engine::new();
        a.set_voice(0, sounding(330.0));
        b.set_voice(0, sounding(330.0));
        let mut x = [0.0f32; 2048];
        let mut y = [0.0f32; 2048];
        a.render(&mut x);
        b.render(&mut y);
        assert_eq!(x.map(|v| v.to_bits()), y.map(|v| v.to_bits()));
    }

    /// A rough host throughput check: the RP2350 runs the same scalar code at
    /// 200 MHz, so leaving a large margin here is the budget proof.
    #[test]
    fn renders_far_faster_than_real_time() {
        use std::time::Instant;
        let mut engine = Engine::new();
        for i in 0..MAX_VOICES {
            engine.set_voice(i, sounding(110.0 * (i as f32 + 1.0)));
        }
        let seconds = 2.0f32;
        let samples = (SAMPLE_RATE * seconds) as usize;
        let mut buffer = [0.0f32; 1024];
        let start = Instant::now();
        let mut rendered = 0;
        while rendered < samples {
            let n = (samples - rendered).min(buffer.len());
            engine.render(&mut buffer[..n]);
            rendered += n;
        }
        let elapsed = start.elapsed().as_secs_f32();
        let realtime = seconds / elapsed;
        // The host is not the target; this is deliberately loose. A 200 MHz
        // M33 needs well under 20 % of one core for the same work.
        assert!(realtime > 50.0, "only {realtime:.1}x real time");
        std::println!("engine throughput: {realtime:.0}x real time on this host");
    }

    #[test]
    fn the_first_master_setting_applies_at_once() {
        // Startup: the first call is the boot value, so a requested zero is
        // silent from the first sample instead of gliding down from 0.8.
        let mut engine = Engine::new();
        engine.set_voice(0, sounding(220.0));
        engine.set_master(0.0);
        let mut out = [1.0f32; 480];
        engine.render(&mut out);
        assert!(
            out.iter().all(|x| *x == 0.0),
            "startup master zero was not silent"
        );

        // Later calls stay smoothed: one sample cannot reach full scale.
        engine.set_master(1.0);
        let mut out = [1.0f32; 1];
        engine.render(&mut out);
        assert!(out[0].abs() < 0.01, "smoothed sample {}", out[0]);
    }

    #[test]
    fn master_volume_scales_the_output() {
        let mut quiet = Engine::new();
        let mut loud = Engine::new();
        quiet.set_voice(0, sounding(220.0));
        loud.set_voice(0, sounding(220.0));
        quiet.set_master(0.05);
        loud.set_master(1.0);
        let mut a = [0.0f32; 4800];
        let mut b = [0.0f32; 4800];
        quiet.render(&mut a);
        loud.render(&mut b);
        let ra = a.iter().map(|x| x * x).sum::<f32>();
        let rb = b.iter().map(|x| x * x).sum::<f32>();
        assert!(rb > ra * 10.0);
    }
}
