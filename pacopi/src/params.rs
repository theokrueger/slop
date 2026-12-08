//! The patch parameter inventory.
//!
//! Every per-instrument setting is a continuous, normalised `0.0..=1.0` value.
//! That is deliberate: the SH-101 had switches and sliders, but a switched
//! parameter cannot be stored in a patch as a number without inventing a second
//! representation. Three-position panel selectors are therefore read as
//! detented values ([`Curve::Detent`]), while the VCO range is a continuous
//! pot. The patch is still a flat `[f32; PARAM_COUNT]` that saves and loads
//! byte-for-byte.
//!
//! `ParamSpec` owns the mapping from the normalised pot value to engineering
//! units, the wire name used by the simulator, the panel label, and the detent
//! labels. The DSP never sees a normalised value: [`crate::state`] maps it once
//! per control tick.

use crate::dsp::{clamp01, exp_map};

/// How many continuous patch parameters an instrument has.
pub const PARAM_COUNT: usize = 30;

/// Panel section a parameter belongs to.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum ParamGroup {
    Vco,
    Mixer,
    Vcf,
    Env,
    Lfo,
    Controller,
}

impl ParamGroup {
    pub const ALL: [Self; 6] = [
        Self::Vco,
        Self::Mixer,
        Self::Vcf,
        Self::Env,
        Self::Lfo,
        Self::Controller,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Vco => "vco",
            Self::Mixer => "mixer",
            Self::Vcf => "vcf",
            Self::Env => "env",
            Self::Lfo => "lfo",
            Self::Controller => "controller",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Vco => "VCO",
            Self::Mixer => "SOURCE MIXER",
            Self::Vcf => "VCF",
            Self::Env => "ENV / VCA",
            Self::Lfo => "LFO",
            Self::Controller => "CONTROLLER",
        }
    }
}

/// How a normalised knob position becomes an engineering value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Curve {
    /// Linear between two end points (either may be larger).
    Lin(f32, f32),
    /// Exponential between two positive end points (musical time/frequency).
    Exp(f32, f32),
    /// `count` evenly spaced detents; the mapped value is the index `0..count-1`.
    Detent(u8),
    /// Centre-zero, mapped to `-max..=max`.
    Bipolar(f32),
}

impl Curve {
    /// Wire name of the curve's shape, for the UI.
    pub const fn kind(self) -> &'static str {
        match self {
            Self::Lin(_, _) => "linear",
            Self::Exp(_, _) => "exp",
            Self::Detent(_) => "detent",
            Self::Bipolar(_) => "bipolar",
        }
    }

    /// End points in engineering units (0..count for a detent).
    pub const fn bounds(self) -> (f32, f32) {
        match self {
            Self::Lin(a, b) | Self::Exp(a, b) => (a, b),
            Self::Detent(count) => (0.0, count.saturating_sub(1) as f32),
            Self::Bipolar(max) => (-max, max),
        }
    }

    /// Map a normalised position to the parameter's value.
    pub fn map(self, n: f32) -> f32 {
        let n = clamp01(n);
        match self {
            Self::Lin(a, b) => a + (b - a) * n,
            Self::Exp(a, b) => exp_map(n, a, b),
            Self::Detent(count) => {
                let count = count.max(1) as f32;
                libm::roundf(n * (count - 1.0)).clamp(0.0, count - 1.0)
            }
            Self::Bipolar(max) => (n * 2.0 - 1.0) * max,
        }
    }
}

/// Unit used by the UI when formatting a mapped value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    None,
    Hz,
    Seconds,
    Percent,
    Cents,
    Semitones,
    Bpm,
}

/// One parameter's full description.
#[derive(Clone, Copy, Debug)]
pub struct ParamSpec {
    pub name: &'static str,
    pub label: &'static str,
    pub group: ParamGroup,
    pub curve: Curve,
    pub unit: Unit,
    /// Normalised value at power-on.
    pub default: f32,
    /// Detent labels, empty for continuous parameters.
    pub options: &'static [&'static str],
}

macro_rules! params {
    (
        $(
            $variant:ident = $name:literal, $label:literal, $group:ident,
            $curve:expr, $unit:ident, $default:expr, $options:expr;
        )*
    ) => {
        /// One continuous patch parameter.
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
        #[repr(u8)]
        pub enum ParamId {
            $( $variant, )*
        }

        impl ParamId {
            pub const ALL: [Self; PARAM_COUNT] = [ $( Self::$variant, )* ];

            pub const fn index(self) -> usize {
                self as usize
            }

            pub const fn name(self) -> &'static str {
                match self { $( Self::$variant => $name, )* }
            }

            pub const fn label(self) -> &'static str {
                match self { $( Self::$variant => $label, )* }
            }

            pub const fn group(self) -> ParamGroup {
                match self { $( Self::$variant => ParamGroup::$group, )* }
            }

            pub const fn spec(self) -> ParamSpec {
                match self {
                    $(
                        Self::$variant => ParamSpec {
                            name: $name,
                            label: $label,
                            group: ParamGroup::$group,
                            curve: $curve,
                            unit: Unit::$unit,
                            default: $default,
                            options: $options,
                        },
                    )*
                }
            }

            pub fn from_name(name: &str) -> Option<Self> {
                Self::ALL
                    .iter()
                    .copied()
                    .find(|param| param.name().eq_ignore_ascii_case(name))
            }

            pub fn from_index(index: usize) -> Option<Self> {
                Self::ALL.get(index).copied()
            }

            /// Power-on normalised value.
            pub const fn default_value(self) -> f32 {
                self.spec().default
            }
        }
    };
}

params! {
    VcoRange = "vco-range", "RANGE", Vco, Curve::Lin(0.0, 36.0), Semitones, 1.0 / 3.0, &[];
    VcoTune = "vco-tune", "TUNE", Vco, Curve::Bipolar(50.0), Cents, 0.5, &[];
    PulseWidth = "pulse-width", "PULSE WIDTH", Vco, Curve::Lin(0.5, 0.05), Percent, 0.0, &[];
    PwmMode = "pwm-mode", "PWM MODE", Vco, Curve::Detent(3), None, 0.0, &["MAN", "LFO", "ENV"];
    PwmDepth = "pwm-depth", "PWM DEPTH", Vco, Curve::Lin(0.0, 1.0), Percent, 0.0, &[];
    PulseLevel = "pulse-level", "PULSE", Mixer, Curve::Lin(0.0, 1.0), Percent, 0.8, &[];
    SawLevel = "saw-level", "SAW", Mixer, Curve::Lin(0.0, 1.0), Percent, 0.8, &[];
    SubLevel = "sub-level", "SUB OSC", Mixer, Curve::Lin(0.0, 1.0), Percent, 0.0, &[];
    SubWave = "sub-wave", "SUB WAVE", Mixer, Curve::Detent(3), None, 0.0, &["1 OCT", "2 OCT", "2 OCT N"];
    NoiseLevel = "noise-level", "NOISE", Mixer, Curve::Lin(0.0, 1.0), Percent, 0.0, &[];
    Cutoff = "cutoff", "CUTOFF", Vcf, Curve::Exp(10.0, 20_000.0), Hz, 0.55, &[];
    Resonance = "resonance", "RESONANCE", Vcf, Curve::Lin(0.0, 1.0), Percent, 0.25, &[];
    EnvDepth = "env-depth", "ENV DEPTH", Vcf, Curve::Lin(0.0, 1.0), Percent, 0.35, &[];
    ModDepth = "mod-depth", "MOD DEPTH", Vcf, Curve::Lin(0.0, 1.0), Percent, 0.0, &[];
    KeyFollow = "key-follow", "KEY FOLLOW", Vcf, Curve::Lin(0.0, 1.0), Percent, 0.5, &[];
    Hpf = "hpf", "HPF", Vcf, Curve::Exp(20.0, 5_000.0), Hz, 0.0, &[];
    VcaMode = "vca-mode", "VCA", Env, Curve::Detent(2), None, 0.0, &["ENV", "GATE"];
    Attack = "attack", "ATTACK", Env, Curve::Exp(0.0015, 4.0), Seconds, 0.0, &[];
    Decay = "decay", "DECAY", Env, Curve::Exp(0.002, 10.0), Seconds, 0.55, &[];
    Sustain = "sustain", "SUSTAIN", Env, Curve::Lin(0.0, 1.0), Percent, 0.8, &[];
    Release = "release", "RELEASE", Env, Curve::Exp(0.002, 10.0), Seconds, 0.5, &[];
    EnvTrig = "env-trig", "TRIG", Env, Curve::Detent(3), None, 0.0, &["GATE+TRIG", "GATE", "LFO"];
    LfoRate = "lfo-rate", "RATE", Lfo, Curve::Exp(0.1, 30.0), Hz, 0.5, &[];
    LfoWave = "lfo-wave", "WAVE", Lfo, Curve::Detent(3), None, 0.0, &["TRI", "SQR", "NOISE"];
    LfoPitch = "lfo-pitch", "PITCH MOD", Lfo, Curve::Lin(0.0, 1.0), Percent, 0.0, &[];
    Volume = "volume", "PATCH LEVEL", Controller, Curve::Lin(0.0, 1.0), Percent, 0.8, &[];
    Portamento = "portamento", "PORTA", Controller, Curve::Lin(0.0, 5.0), Seconds, 0.0, &[];
    PortaMode = "porta-mode", "PORTA MODE", Controller, Curve::Detent(3), None, 0.0, &["AUTO", "OFF", "ON"];
    BendVco = "bend-vco", "VCO BEND", Controller, Curve::Lin(0.0, 1.0), Percent, 0.5, &[];
    BendVcf = "bend-vcf", "VCF BEND", Controller, Curve::Lin(0.0, 1.0), Percent, 0.0, &[];
}

impl ParamId {
    /// Mapped value for the current patch value.
    pub fn map_value(self, normalized: f32) -> f32 {
        self.spec().curve.map(normalized)
    }

    /// Detent index for selector-style parameters (0 for continuous ones).
    pub fn detent(self, normalized: f32) -> usize {
        match self.spec().curve {
            Curve::Detent(_) => self.map_value(normalized) as usize,
            _ => 0,
        }
    }
}

/// An instrument patch: one normalised value per parameter.
///
/// This is the value that is stored, loaded and copied. A patch has no
/// target-specific fields and no pointer-sized enum, so serialising it is just
/// 30 little-endian `f32`s (see [`crate::bank`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Patch {
    pub values: [f32; PARAM_COUNT],
}

impl Default for Patch {
    fn default() -> Self {
        let mut patch = Self {
            values: [0.0; PARAM_COUNT],
        };
        for param in ParamId::ALL {
            patch.values[param.index()] = param.default_value();
        }
        patch
    }
}

impl Patch {
    /// The power-on patch.
    pub fn init() -> Self {
        Self::default()
    }

    pub fn get(&self, param: ParamId) -> f32 {
        self.values[param.index()]
    }

    pub fn set(&mut self, param: ParamId, normalized: f32) {
        self.values[param.index()] = clamp01(normalized);
    }

    /// Set from a value in engineering units (inverse of the curve where it is
    /// meaningful); used by the factory patches and tests.
    pub fn set_mapped(&mut self, param: ParamId, value: f32) {
        let n = match param.spec().curve {
            Curve::Lin(a, b) => {
                if (b - a).abs() < f32::EPSILON {
                    0.0
                } else {
                    (value - a) / (b - a)
                }
            }
            Curve::Exp(a, b) => libm::logf(value.max(a) / a) / libm::logf(b / a),
            Curve::Detent(_) => value,
            Curve::Bipolar(max) => value / (2.0 * max) + 0.5,
        };
        self.set(param, n);
    }

    /// Mapped value of one parameter.
    pub fn mapped(&self, param: ParamId) -> f32 {
        param.map_value(self.get(param))
    }

    /// Detent index of a selector-style parameter.
    pub fn detent(&self, param: ParamId) -> usize {
        param.detent(self.get(param))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn every_parameter_is_dense_and_round_trips_by_name() {
        assert_eq!(ParamId::ALL.len(), PARAM_COUNT);
        for (index, param) in ParamId::ALL.into_iter().enumerate() {
            assert_eq!(param.index(), index);
            assert_eq!(ParamId::from_index(index), Some(param));
            assert_eq!(ParamId::from_name(param.name()), Some(param));
            assert_eq!(
                ParamId::from_name(&param.name().to_uppercase()),
                Some(param)
            );
            assert!(!param.label().is_empty());
        }
        assert_eq!(ParamId::from_name("nope"), None);
        assert_eq!(ParamId::from_index(PARAM_COUNT), None);
    }

    #[test]
    fn groups_cover_every_parameter() {
        let mut count = 0;
        for group in ParamGroup::ALL {
            for param in ParamId::ALL {
                if param.group() == group {
                    count += 1;
                    assert_eq!(param.group().name(), group.name());
                    assert_eq!(param.spec().group, group);
                }
            }
        }
        assert_eq!(count, PARAM_COUNT);
    }

    #[test]
    fn curves_hit_their_documented_ends() {
        assert_eq!(Curve::Lin(0.0, 10.0).map(-1.0), 0.0);
        assert_eq!(Curve::Lin(0.0, 10.0).map(2.0), 10.0);
        assert!((Curve::Exp(10.0, 20_000.0).map(0.5) - 447.2).abs() < 1.0);
        assert_eq!(Curve::Detent(4).map(0.0), 0.0);
        assert_eq!(Curve::Detent(4).map(0.34), 1.0);
        assert_eq!(Curve::Detent(4).map(0.5), 2.0);
        assert_eq!(Curve::Detent(4).map(1.0), 3.0);
        assert_eq!(Curve::Bipolar(50.0).map(0.0), -50.0);
        assert_eq!(Curve::Bipolar(50.0).map(0.5), 0.0);
        assert_eq!(Curve::Bipolar(50.0).map(1.0), 50.0);
    }

    #[test]
    fn detents_are_stable_in_the_middle_of_each_step() {
        for param in ParamId::ALL {
            if !matches!(param.spec().curve, Curve::Detent(_)) {
                continue;
            }
            let count = match param.spec().curve {
                Curve::Detent(n) => n as usize,
                _ => 0,
            };
            assert_eq!(param.spec().options.len(), count);
            for i in 0..count {
                let n = (i as f32 + 0.5) / count as f32;
                assert_eq!(param.detent(n), i, "{param:?} at {n}");
            }
        }
    }

    #[test]
    fn a_three_position_selector_reads_its_three_levels() {
        for param in [
            ParamId::PwmMode,
            ParamId::SubWave,
            ParamId::EnvTrig,
            ParamId::LfoWave,
            ParamId::PortaMode,
        ] {
            assert_eq!(param.spec().curve, Curve::Detent(3));
            assert_eq!(param.detent(0.0), 0, "{param:?}");
            assert_eq!(param.detent(0.5), 1, "{param:?}");
            assert_eq!(param.detent(1.0), 2, "{param:?}");
        }
    }

    #[test]
    fn a_default_patch_is_in_range_and_maps_to_sane_values() {
        let patch = Patch::init();
        for param in ParamId::ALL {
            let n = patch.get(param);
            assert!((0.0..=1.0).contains(&n), "{param:?} = {n}");
            let mapped = patch.mapped(param);
            match param.spec().curve {
                Curve::Lin(a, b) => assert!(mapped >= a.min(b) && mapped <= a.max(b)),
                Curve::Exp(a, b) => assert!(mapped >= a && mapped <= b),
                Curve::Detent(count) => assert!(mapped < count as f32),
                Curve::Bipolar(max) => assert!(mapped.abs() <= max),
            }
        }
        assert!((patch.mapped(ParamId::VcoRange) - 12.0).abs() < 1e-4, "8'");
        assert_eq!(patch.detent(ParamId::PwmMode), 0, "MAN");
        assert_eq!(patch.detent(ParamId::VcaMode), 0, "ENV");
        assert!((patch.mapped(ParamId::Cutoff) - 654.0).abs() < 10.0);
    }

    #[test]
    fn set_mapped_inverts_the_common_curves() {
        let mut patch = Patch::init();
        for (param, value) in [
            (ParamId::Cutoff, 1_234.0),
            (ParamId::Attack, 0.25),
            (ParamId::VcoTune, -22.0),
            (ParamId::Sustain, 0.42),
        ] {
            patch.set_mapped(param, value);
            assert!(
                (patch.mapped(param) - value).abs() < 0.01,
                "{param:?}: {} vs {value}",
                patch.mapped(param)
            );
        }
    }

    #[test]
    fn patch_values_clamp_so_serialization_never_sees_nan_or_out_of_range() {
        let mut patch = Patch::init();
        patch.set(ParamId::Volume, f32::NAN);
        assert_eq!(patch.get(ParamId::Volume), 0.0);
        patch.set(ParamId::Volume, 3.0);
        assert_eq!(patch.get(ParamId::Volume), 1.0);
        patch.set(ParamId::Volume, -3.0);
        assert_eq!(patch.get(ParamId::Volume), 0.0);
    }
}
