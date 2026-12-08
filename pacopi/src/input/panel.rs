//! The panel inventory: every control the instrument has, and one snapshot of
//! all of them.
//!
//! This module is the single source of truth for *what the panel is*. Backends
//! ([`crate::input::sim_input`], [`crate::input::rp2350_input`]) only say how
//! each control is read; they take the inventory from here, so the simulator and
//! the board can never disagree about which controls exist, how they are named,
//! or which section they sit in.
//!
//! # Three kinds, not four
//!
//! The SH-101's selectors are represented as **continuous knob values** with
//! detents (see [`crate::params`]), because a patch is stored as a flat array
//! of normalised `f32`s. On the board a three-position selector is a real
//! switch whose common feeds a mux channel at GND/mid/+3V3; the firmware snaps
//! that reading to one of three detents. The VCO range is a continuous pot.
//! Momentary buttons and genuinely latching performance switches (ARP, HOLD)
//! stay separate; they are performance state, not patch data.
//!
//! | Kind | Id enum | Snapshot | What it is |
//! | --- | --- | --- | --- |
//! | Momentary | [`ButtonId`] | [`ButtonState`] | key or panel press |
//! | Latching | [`SwitchId`] | [`SwitchState`] | performance toggle |
//! | Continuous | [`KnobId`] | [`KnobState`] | 30 patch params + master + BPM + 2 bend axes |
//!
//! # The panel
//!
//! Left to right within each section; [`KnobId`] keeps the patch-parameter
//! order instead.  `MUX_MAP` in `input::rp2350_input` says which mux channel
//! drives which knob.
//!
//! ```text
//! VCO          Range (continuous), Tune, Pulse Width, PWM Depth, PWM Mode
//! MIXER        Pulse, Saw, Sub, Noise, Sub Wave
//! VCF          Cutoff, Resonance, Env Depth, Mod Depth, Key Follow, HPF
//! ENV / VCA    VCA mode, Attack, Decay, Sustain, Release, Trig
//! LFO          Rate, Pitch Mod, Wave
//! CONTROLLER   Patch Level, VCO Bend, VCF Bend, Portamento, Porta Mode
//! PERFORMANCE  Bend X (H, pitch), Bend Y (V, filter) on a thumbstick, Master,
//!              BPM
//! SEQUENCER    16 step buttons (the stored 16-step track)
//! TRANSPORT    Save, Load, Play, Arp, Hold, Transpose, Clear sequence,
//!              three-position Octave switch
//! KEYS         32 momentary keys, F2..C5 (2.5 octaves)
//! ```

use crate::params::{PARAM_COUNT, ParamId};

use super::switch::SwitchPosition;

/// Logical section of the panel.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum ControlGroup {
    Vco,
    Mixer,
    Vcf,
    Env,
    Lfo,
    Controller,
    Performance,
    Sequencer,
    Instrument,
    Keys,
}

impl ControlGroup {
    pub const ALL: [Self; 10] = [
        Self::Vco,
        Self::Mixer,
        Self::Vcf,
        Self::Env,
        Self::Lfo,
        Self::Controller,
        Self::Performance,
        Self::Sequencer,
        Self::Instrument,
        Self::Keys,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Vco => "vco",
            Self::Mixer => "mixer",
            Self::Vcf => "vcf",
            Self::Env => "env",
            Self::Lfo => "lfo",
            Self::Controller => "controller",
            Self::Performance => "performance",
            Self::Sequencer => "sequencer",
            Self::Instrument => "instrument",
            Self::Keys => "keys",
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
            Self::Performance => "BENDER",
            Self::Sequencer => "SEQUENCER",
            Self::Instrument => "INSTRUMENT",
            Self::Keys => "KEYS",
        }
    }
}

macro_rules! inventory {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $group:ident { $( $variant:ident = $label:literal ),* $(,)? }
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
        #[repr(u8)]
        $vis enum $name {
            $( $( $variant, )* )*
        }

        impl $name {
            pub const ALL: [Self; Self::COUNT] = [ $( $( Self::$variant, )* )* ];
            pub const COUNT: usize = [ $( $( Self::$variant, )* )* ].len();

            pub const fn index(self) -> usize {
                self as usize
            }

            pub const fn bit(self) -> u64 {
                assert!(Self::COUNT <= 64, "a u64 mask holds at most 64 controls");
                1u64 << self.index()
            }

            pub const fn group(self) -> ControlGroup {
                match self {
                    $( $( Self::$variant => ControlGroup::$group, )* )*
                }
            }

            pub const fn name(self) -> &'static str {
                match self {
                    $( $( Self::$variant => $label, )* )*
                }
            }

            pub fn from_name(name: &str) -> Option<Self> {
                Self::ALL
                    .iter()
                    .copied()
                    .find(|control| control.name().eq_ignore_ascii_case(name))
            }

            pub fn from_index(index: usize) -> Option<Self> {
                Self::ALL.get(index).copied()
            }

            pub fn in_group(group: ControlGroup) -> impl Iterator<Item = Self> {
                Self::ALL
                    .into_iter()
                    .filter(move |control| control.group() == group)
            }
        }
    };
}

inventory! {
    /// A momentary button physically present on the panel.
    ///
    /// The playable keys come first, so `Key0`..`Key31` occupy bits
    /// `0..KEY_COUNT`; [`ButtonId::key_index`] relies on that and a test pins it.
    pub enum ButtonId {
        Keys {
            Key0 = "key0",
            Key1 = "key1",
            Key2 = "key2",
            Key3 = "key3",
            Key4 = "key4",
            Key5 = "key5",
            Key6 = "key6",
            Key7 = "key7",
            Key8 = "key8",
            Key9 = "key9",
            Key10 = "key10",
            Key11 = "key11",
            Key12 = "key12",
            Key13 = "key13",
            Key14 = "key14",
            Key15 = "key15",
            Key16 = "key16",
            Key17 = "key17",
            Key18 = "key18",
            Key19 = "key19",
            Key20 = "key20",
            Key21 = "key21",
            Key22 = "key22",
            Key23 = "key23",
            Key24 = "key24",
            Key25 = "key25",
            Key26 = "key26",
            Key27 = "key27",
            Key28 = "key28",
            Key29 = "key29",
            Key30 = "key30",
            Key31 = "key31",
        },
        Sequencer {
            Seq1Step1 = "seq-1-1",
            Seq1Step2 = "seq-1-2",
            Seq1Step3 = "seq-1-3",
            Seq1Step4 = "seq-1-4",
            Seq2Step1 = "seq-2-1",
            Seq2Step2 = "seq-2-2",
            Seq2Step3 = "seq-2-3",
            Seq2Step4 = "seq-2-4",
            Seq3Step1 = "seq-3-1",
            Seq3Step2 = "seq-3-2",
            Seq3Step3 = "seq-3-3",
            Seq3Step4 = "seq-3-4",
            Seq4Step1 = "seq-4-1",
            Seq4Step2 = "seq-4-2",
            Seq4Step3 = "seq-4-3",
            Seq4Step4 = "seq-4-4",
        },
        Instrument {
            Save = "save",
            Load = "load",
            Play = "play",
            Arp = "arp",
            Hold = "hold",
            Transpose = "transpose",
            OctaveUp = "octave-up",
            OctaveDown = "octave-down",
            SeqClear = "seq-clear",
        },
    }
}

/// How many keys the keyboard has.
pub const KEY_COUNT: usize = 32;

/// How many measures the 16 physical step buttons are laid out in.
pub const SEQUENCER_MEASURES: usize = 1;

/// How many steps each physical row holds.
pub const SEQUENCER_STEPS: usize = 16;

/// Step buttons in one page/window.
pub const STEP_BUTTONS: usize = SEQUENCER_MEASURES * SEQUENCER_STEPS;

/// MIDI note number of the lowest key: F2 (C4 = 60), matching the SH-101's
/// 32-key F-scale keyboard. At 8' it sounds one octave higher, as on the
/// original.
pub const KEY_BASE_MIDI: u8 = 41;

/// Human-readable name of every key, lowest first: `F2`, `F#2`, …, `C5`.
pub const KEY_NAMES: [&str; KEY_COUNT] = [
    "F2", "F#2", "G2", "G#2", "A2", "A#2", "B2", "C3", "C#3", "D3", "D#3", "E3", "F3", "F#3", "G3",
    "G#3", "A3", "A#3", "B3", "C4", "C#4", "D4", "D#4", "E4", "F4", "F#4", "G4", "G#4", "A4",
    "A#4", "B4", "C5",
];

/// Whether the key at `index` is a black key.
///
/// The pattern is relative to the lowest key, F: within an octave the black
/// keys sit 1, 3, 5, 8 and 10 semitones above F (F#, G#, A#, C#, D#).
pub const fn key_is_black(index: usize) -> bool {
    matches!(index % 12, 1 | 3 | 5 | 8 | 10)
}

/// MIDI note number of the key at `index`.
pub const fn key_midi(index: usize) -> u8 {
    assert!(index < KEY_COUNT, "key index out of range");
    KEY_BASE_MIDI + index as u8
}

/// Name of the key at `index`.
pub const fn key_name(index: usize) -> &'static str {
    assert!(index < KEY_COUNT, "key index out of range");
    KEY_NAMES[index]
}

impl ButtonId {
    pub const fn is_key(self) -> bool {
        self.index() < KEY_COUNT
    }

    pub const fn key_index(self) -> Option<usize> {
        if self.is_key() {
            Some(self.index())
        } else {
            None
        }
    }

    pub const fn key_midi(self) -> Option<u8> {
        match self.key_index() {
            Some(index) => Some(key_midi(index)),
            None => None,
        }
    }

    /// 0-based step index (0..16) for a step button.
    pub const fn step_index(self) -> Option<usize> {
        let offset = self.index().wrapping_sub(KEY_COUNT);
        if offset >= STEP_BUTTONS {
            return None;
        }
        Some(offset)
    }

    /// 1-based `(measure, step)` for the panel, matching the wire names.
    pub const fn sequencer_position(self) -> Option<(usize, usize)> {
        match self.step_index() {
            Some(offset) => Some((offset / SEQUENCER_STEPS + 1, offset % SEQUENCER_STEPS + 1)),
            None => None,
        }
    }
}

inventory! {
    /// A latching performance control. These are not part of a patch; they are
    /// the player's live state and are latched by the backend from a button.
    pub enum SwitchId {
        Performance {
            ArpEnabled = "arp-enabled",
            Hold = "hold",
            BendLfo = "bend-lfo",
        },
    }
}

/// Knobs after the patch parameters: the two bender axes, master volume and BPM.
pub const BEND_X: usize = PARAM_COUNT;
pub const BEND_Y: usize = PARAM_COUNT + 1;
pub const MASTER: usize = PARAM_COUNT + 2;
pub const BPM: usize = PARAM_COUNT + 3;

inventory! {
    /// A continuous control. The first [`PARAM_COUNT`] are patch parameters in
    /// [`ParamId`] order; the last four are the two bender axes, master and BPM.
    pub enum KnobId {
        Vco {
            VcoRange = "vco-range",
            VcoTune = "vco-tune",
            PulseWidth = "pulse-width",
            PwmMode = "pwm-mode",
            PwmDepth = "pwm-depth",
        },
        Mixer {
            PulseLevel = "pulse-level",
            SawLevel = "saw-level",
            SubLevel = "sub-level",
            SubWave = "sub-wave",
            NoiseLevel = "noise-level",
        },
        Vcf {
            Cutoff = "cutoff",
            Resonance = "resonance",
            EnvDepth = "env-depth",
            ModDepth = "mod-depth",
            KeyFollow = "key-follow",
            Hpf = "hpf",
        },
        Env {
            VcaMode = "vca-mode",
            Attack = "attack",
            Decay = "decay",
            Sustain = "sustain",
            Release = "release",
            EnvTrig = "env-trig",
        },
        Lfo {
            LfoRate = "lfo-rate",
            LfoWave = "lfo-wave",
            LfoPitch = "lfo-pitch",
        },
        Controller {
            Volume = "volume",
            Portamento = "portamento",
            PortaMode = "porta-mode",
            BendVco = "bend-vco",
            BendVcf = "bend-vcf",
        },
        Performance {
            BendX = "bend-x",
            BendY = "bend-y",
            Master = "master",
            Bpm = "bpm",
        },
    }
}

impl KnobId {
    /// The patch parameter behind this knob, `None` for the bender axes.
    pub const fn param(self) -> Option<ParamId> {
        if self.index() < PARAM_COUNT {
            Some(ParamId::ALL[self.index()])
        } else {
            None
        }
    }

    /// The knob that edits a patch parameter.
    pub const fn from_param(param: ParamId) -> Self {
        // The two enums are deliberately in the same order; a test pins this.
        Self::ALL[param.index()]
    }

    pub const fn is_bend(self) -> bool {
        matches!(self, Self::BendX | Self::BendY)
    }

    /// Whether this knob is the global master volume rather than patch data.
    pub const fn is_master(self) -> bool {
        matches!(self, Self::Master)
    }

    /// Whether this knob is the global sequencer tempo.
    pub const fn is_bpm(self) -> bool {
        matches!(self, Self::Bpm)
    }
}

/// One instantaneous snapshot of every button: bit `n` = [`ButtonId::index`] `n`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct ButtonState {
    mask: u64,
}

impl ButtonState {
    pub const EMPTY: Self = Self { mask: 0 };

    pub const fn from_bits(mask: u64) -> Self {
        Self { mask }
    }

    pub const fn bits(&self) -> u64 {
        self.mask
    }

    pub const fn is_pressed(&self, button: ButtonId) -> bool {
        self.mask & button.bit() != 0
    }

    pub fn set_pressed(&mut self, button: ButtonId, pressed: bool) {
        if pressed {
            self.mask |= button.bit();
        } else {
            self.mask &= !button.bit();
        }
    }

    pub fn pressed(&self) -> impl Iterator<Item = ButtonId> + '_ {
        ButtonId::ALL
            .into_iter()
            .filter(move |button| self.is_pressed(*button))
    }

    pub fn pressed_in(&self, group: ControlGroup) -> impl Iterator<Item = ButtonId> + '_ {
        ButtonId::in_group(group).filter(move |button| self.is_pressed(*button))
    }

    pub fn keys(&self) -> impl Iterator<Item = ButtonId> + '_ {
        self.pressed_in(ControlGroup::Keys)
    }

    pub fn key_indices(&self) -> impl Iterator<Item = usize> + '_ {
        ButtonId::in_group(ControlGroup::Keys).filter_map(move |key| {
            if self.is_pressed(key) {
                key.key_index()
            } else {
                None
            }
        })
    }
}

/// One instantaneous snapshot of every switch: bit `n` = [`SwitchId::index`] `n`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct SwitchState {
    mask: u64,
}

impl SwitchState {
    pub const EMPTY: Self = Self { mask: 0 };

    pub const fn from_bits(mask: u64) -> Self {
        Self { mask }
    }

    pub const fn bits(&self) -> u64 {
        self.mask
    }

    pub const fn position(&self, switch: SwitchId) -> SwitchPosition {
        SwitchPosition::from_bool(self.mask & switch.bit() != 0)
    }

    pub const fn is_on(&self, switch: SwitchId) -> bool {
        self.mask & switch.bit() != 0
    }

    pub fn set_position(&mut self, switch: SwitchId, position: SwitchPosition) {
        if position.is_on() {
            self.mask |= switch.bit();
        } else {
            self.mask &= !switch.bit();
        }
    }

    pub fn set_on(&mut self, switch: SwitchId, on: bool) {
        self.set_position(switch, SwitchPosition::from_bool(on));
    }

    pub fn toggle(&mut self, switch: SwitchId) {
        self.mask ^= switch.bit();
    }

    pub fn on(&self) -> impl Iterator<Item = SwitchId> + '_ {
        SwitchId::ALL.into_iter().filter(move |id| self.is_on(*id))
    }

    pub fn on_in(&self, group: ControlGroup) -> impl Iterator<Item = SwitchId> + '_ {
        SwitchId::in_group(group).filter(move |id| self.is_on(*id))
    }
}

/// One knob reading: its calibrated range and the current raw value.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct KnobReading {
    pub min: f32,
    pub max: f32,
    pub value: f32,
}

impl KnobReading {
    pub const fn new(min: f32, max: f32) -> Self {
        Self {
            min,
            max,
            value: min,
        }
    }

    pub const DEFAULT: Self = Self::new(0.0, 1.0);

    /// Current position scaled to `0.0..=1.0`, clamped to the ends.
    ///
    /// A degenerate range or a non-finite reading reports `0.0`, which is what
    /// an uncalibrated, absent or misbehaving knob should look like; a NaN must
    /// not reach the patch.
    pub fn normalized(&self) -> f32 {
        let span = self.max - self.min;
        if span.abs() <= f32::EPSILON {
            return 0.0;
        }
        let normalized = (self.value - self.min) / span;
        if normalized.is_finite() {
            normalized.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

impl Default for KnobReading {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One instantaneous snapshot of every knob.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct KnobState {
    readings: [KnobReading; KnobId::COUNT],
}

impl KnobState {
    pub const fn new() -> Self {
        Self {
            readings: [KnobReading::DEFAULT; KnobId::COUNT],
        }
    }

    pub const fn reading(&self, knob: KnobId) -> KnobReading {
        self.readings[knob.index()]
    }

    pub fn normalized(&self, knob: KnobId) -> f32 {
        self.reading(knob).normalized()
    }

    pub fn set_reading(&mut self, knob: KnobId, reading: KnobReading) {
        self.readings[knob.index()] = reading;
    }

    pub fn set_range(&mut self, knob: KnobId, min: f32, max: f32) {
        let position = self.normalized(knob);
        let entry = &mut self.readings[knob.index()];
        entry.min = min;
        entry.max = max;
        entry.value = min + position * (max - min);
    }

    pub fn set_value(&mut self, knob: KnobId, value: f32) {
        self.readings[knob.index()].value = value;
    }

    pub fn set_normalized(&mut self, knob: KnobId, normalized: f32) {
        let entry = &mut self.readings[knob.index()];
        let fraction = normalized.clamp(0.0, 1.0);
        entry.value = entry.min + fraction * (entry.max - entry.min);
    }
}

impl Default for KnobState {
    fn default() -> Self {
        Self::new()
    }
}

/// Everything the panel reports at one instant.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PanelState {
    pub buttons: ButtonState,
    pub switches: SwitchState,
    pub knobs: KnobState,
}

impl PanelState {
    pub fn new() -> Self {
        let mut knobs = KnobState::new();
        // The bender thumbstick is self-centring: each axis rests in the middle
        // of its travel, not at the bottom. The hardware backend overwrites
        // these from the ADC, but tests and the resting panel need the centre.
        knobs.set_normalized(KnobId::BendX, 0.5);
        knobs.set_normalized(KnobId::BendY, 0.5);
        knobs.set_normalized(KnobId::Master, 0.8);
        // 120 BPM within the 40..240 range.
        knobs.set_normalized(KnobId::Bpm, 0.4);
        Self {
            buttons: ButtonState::EMPTY,
            switches: SwitchState::EMPTY,
            knobs,
        }
    }

    pub fn release_buttons(&mut self) {
        self.buttons = ButtonState::EMPTY;
    }
}

impl Default for PanelState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    #[test]
    fn every_id_is_dense_unique_and_round_trips() {
        macro_rules! check {
            ($id:ident) => {
                for (index, control) in $id::ALL.into_iter().enumerate() {
                    assert_eq!(control.index(), index, "{control:?} is not at its index");
                    assert_eq!($id::from_index(index), Some(control));
                    assert_eq!($id::from_name(control.name()), Some(control));
                    assert_eq!(control.bit(), 1u64 << index);
                }
                assert_eq!($id::ALL.len(), $id::COUNT);
                assert!($id::from_name("nope").is_none());
                assert!($id::from_index($id::COUNT).is_none());
            };
        }

        check!(ButtonId);
        check!(SwitchId);
        check!(KnobId);

        assert_eq!(ButtonId::from_name("SEQ-2-3"), Some(ButtonId::Seq2Step3));
        assert_eq!(ButtonId::from_name("SEQUENCER-2-3"), None);
    }

    #[test]
    fn the_panel_has_the_inventory_the_sections_call_for() {
        assert_eq!(ButtonId::in_group(ControlGroup::Keys).count(), KEY_COUNT);
        assert_eq!(ButtonId::in_group(ControlGroup::Sequencer).count(), 16);
        assert_eq!(ButtonId::in_group(ControlGroup::Instrument).count(), 9);
        assert_eq!(ButtonId::COUNT, KEY_COUNT + 16 + 9);

        assert_eq!(SwitchId::COUNT, 3);
        assert_eq!(KnobId::COUNT, PARAM_COUNT + 4);
        assert_eq!(KnobId::in_group(ControlGroup::Performance).count(), 4);
    }

    #[test]
    fn every_knob_but_the_bender_is_a_patch_parameter_in_the_same_order() {
        for (index, knob) in KnobId::ALL.into_iter().enumerate() {
            if index < PARAM_COUNT {
                let param = knob.param().unwrap();
                assert_eq!(param.index(), index);
                assert_eq!(ParamId::from_name(knob.name()), Some(param));
                assert_eq!(KnobId::from_param(param), knob);
                assert!(!knob.is_bend());
            } else {
                assert!(knob.param().is_none());
                assert!(knob.is_bend() || knob.is_master() || knob.is_bpm());
            }
        }
    }

    #[test]
    fn no_control_kind_can_overflow_its_mask() {
        assert!(std::hint::black_box(ButtonId::COUNT) <= 64);
        assert!(std::hint::black_box(SwitchId::COUNT) <= 64);
    }

    #[test]
    fn keys_are_the_first_buttons_and_map_onto_f2_c5() {
        assert_eq!(ButtonId::Key0.index(), 0);
        assert_eq!(ButtonId::Key31.key_index(), Some(31));
        assert_eq!(ButtonId::Seq1Step1.key_index(), None);
        assert_eq!(ButtonId::Save.key_index(), None);

        assert_eq!(key_midi(0), 41, "F2");
        assert_eq!(key_midi(KEY_COUNT - 1), 72, "C5");
        assert_eq!(key_name(0), "F2");
        assert_eq!(key_name(KEY_COUNT - 1), "C5");
        assert_eq!(ButtonId::Key31.key_midi(), Some(72));
        assert_eq!(ButtonId::Load.key_midi(), None);
    }

    #[test]
    fn the_keyboard_is_19_white_and_13_black_keys() {
        let black: Vec<&str> = (0..KEY_COUNT)
            .filter(|i| key_is_black(*i))
            .map(key_name)
            .collect();
        assert_eq!(black.len(), 13);
        assert_eq!(KEY_COUNT - black.len(), 19);
        assert_eq!(&black[..5], ["F#2", "G#2", "A#2", "C#3", "D#3"]);
        assert!(black.contains(&"A#4"));
        assert!(!key_is_black(0), "F2 is white");
        assert!(!key_is_black(KEY_COUNT - 1), "C5 is white");
        assert_eq!(KEY_NAMES[12], "F3");
    }

    #[test]
    fn sequencer_buttons_report_their_measure_step_and_page_offset() {
        assert_eq!(ButtonId::Seq1Step1.step_index(), Some(0));
        assert_eq!(ButtonId::Seq2Step3.sequencer_position(), Some((1, 7)));
        assert_eq!(ButtonId::Seq4Step4.step_index(), Some(15));
        assert_eq!(ButtonId::Key0.step_index(), None);
        assert_eq!(ButtonId::Save.sequencer_position(), None);
    }

    #[test]
    fn button_state_tracks_ids_not_raw_indices() {
        let mut state = ButtonState::EMPTY;
        state.set_pressed(ButtonId::Key3, true);
        state.set_pressed(ButtonId::Save, true);
        assert!(state.is_pressed(ButtonId::Key3));
        assert!(state.is_pressed(ButtonId::Save));
        assert!(!state.is_pressed(ButtonId::Key2));

        let held: Vec<ButtonId> = state.pressed().collect();
        assert_eq!(held, std::vec![ButtonId::Key3, ButtonId::Save]);
        assert_eq!(state.key_indices().collect::<Vec<_>>(), std::vec![3]);

        state.set_pressed(ButtonId::Key3, false);
        assert_eq!(state.bits(), ButtonId::Save.bit());
    }

    #[test]
    fn switches_latch_and_flip() {
        let mut switches = SwitchState::EMPTY;
        switches.set_on(SwitchId::ArpEnabled, true);
        switches.set_position(SwitchId::Hold, SwitchPosition::On);
        assert!(switches.is_on(SwitchId::ArpEnabled));
        assert_eq!(switches.position(SwitchId::Hold), SwitchPosition::On);
        switches.toggle(SwitchId::ArpEnabled);
        assert!(!switches.is_on(SwitchId::ArpEnabled));
        assert_eq!(switches.on_in(ControlGroup::Performance).count(), 1);
    }

    #[test]
    fn knob_state_keeps_per_knob_calibration() {
        let mut knobs = KnobState::new();
        assert!(knobs.normalized(KnobId::Attack).abs() < 1e-6);
        knobs.set_normalized(KnobId::Attack, 0.25);
        assert!((knobs.normalized(KnobId::Attack) - 0.25).abs() < 1e-6);

        knobs.set_range(KnobId::Attack, 0.0, 4095.0);
        assert!((knobs.normalized(KnobId::Attack) - 0.25).abs() < 1e-6);
        assert!((knobs.reading(KnobId::Attack).value - 1023.75).abs() < 1e-3);
        knobs.set_normalized(KnobId::Attack, 2.0);
        assert!((knobs.normalized(KnobId::Attack) - 1.0).abs() < 1e-6);

        knobs.set_normalized(KnobId::BendX, 0.5);
        assert!((knobs.normalized(KnobId::BendX) - 0.5).abs() < 1e-6);
        assert!(KnobId::BendX.is_bend());
    }

    #[test]
    fn a_non_finite_reading_normalizes_to_zero() {
        let mut reading = KnobReading::new(0.0, 1.0);
        reading.value = f32::NAN;
        assert_eq!(reading.normalized(), 0.0);
        reading.value = f32::INFINITY;
        assert_eq!(reading.normalized(), 0.0);
        // A broken calibration is just as unusable as a broken value.
        let broken = KnobReading {
            min: f32::NAN,
            max: 1.0,
            value: 0.5,
        };
        assert_eq!(broken.normalized(), 0.0);
    }

    #[test]
    fn panel_state_bundles_all_three_kinds() {
        let mut panel = PanelState::new();
        panel.buttons.set_pressed(ButtonId::Key0, true);
        panel.switches.set_on(SwitchId::ArpEnabled, true);
        panel.knobs.set_normalized(KnobId::Sustain, 0.5);
        assert!(panel.buttons.is_pressed(ButtonId::Key0));
        assert!(panel.switches.is_on(SwitchId::ArpEnabled));
        assert!((panel.knobs.normalized(KnobId::Sustain) - 0.5).abs() < 1e-6);
        panel.release_buttons();
        assert_eq!(panel.buttons, ButtonState::EMPTY);
        assert!(panel.switches.is_on(SwitchId::ArpEnabled));
    }
}
