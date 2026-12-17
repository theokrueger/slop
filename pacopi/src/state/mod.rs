//! Machine state: what the player is asking of the instrument, and when.
//!
//! The pipeline is still `input -> state -> output`. This module is pure logic:
//! it folds panel snapshots into the patch, a held-key stack, an arpeggiator,
//! a step sequencer and the global performance state. It has no hardware
//! dependencies, so the simulator and the RP2350 run the same code.
//!
//! Time is explicit: [`State::tick`] takes a `dt` and advances the sequencer and
//! arpeggiator clocks. Both targets call it at [`crate::dsp::CONTROL_RATE`]
//! (1 kHz), which gives 1 ms note timing and makes the two outputs identical.

use crate::bank::{BPM_MAX, BPM_MIN, Bank};
use crate::dsp::MAX_VOICES;
use crate::input::{
    ButtonId, ButtonState, KEY_COUNT, KnobId, PanelState, STEP_BUTTONS, SwitchId, SwitchState,
};
use crate::params::{Curve, PARAM_COUNT, ParamId, Patch};
use crate::sequence::Step;

/// Control ticks per second. Kept as a constant so timing is explicit.
pub const CONTROL_RATE: f32 = 1_000.0;

/// Control ticks of external-clock silence before the internal clock resumes.
pub const EXTERNAL_TIMEOUT_TICKS: u16 = 1_000;

const LONG_PRESS_TICKS: u16 = 600;
const NOTICE_TICKS: u16 = 1_500;
/// Allow a small tolerance for ADC noise and sliders that stop just short of a rail.
const PICKUP_TOLERANCE: f32 = 0.005;

/// Fraction of a bender axis' full deflection that is ignored around centre.
///
/// In bend units, so `0.08` is ±8 % of full deflection, i.e. ±4 % of the
/// wiper's 0..1 range. The stick is self-centring but not perfectly: ALPS rates
/// the shaft's reset accuracy at ±5° of its 23° travel, and the wiper carries
/// some mechanical slop and ADC noise on top. `bend_x`/`bend_y` are added
/// straight to pitch (`src/output/mod.rs`), where a 5 % offset with `BEND VCO`
/// at half is already ~60 cents, so the released stick has to read exactly 0.0.
///
/// Everything inside this band snaps to 0.0 and the live travel outside it is
/// rescaled so full deflection still reaches ±1. If a built stick rests outside
/// the band, this is the one value to turn (a boot-time centre sample would be
/// the next step if a unit needs more than this).
pub const BEND_DEAD_ZONE: f32 = 0.08;

/// One bender axis: wiper position `0.0..=1.0` to bend `-1.0..=1.0`.
///
/// `0.5` is the stick's rest position. The centre band `±BEND_DEAD_ZONE` reads
/// 0.0; beyond it the remaining travel is stretched back out to ±1.
#[inline]
fn bend_axis(normalised: f32) -> f32 {
    let raw = normalised * 2.0 - 1.0;
    let travel = 1.0 - BEND_DEAD_ZONE;
    let bend = if raw > BEND_DEAD_ZONE {
        (raw - BEND_DEAD_ZONE) / travel
    } else if raw < -BEND_DEAD_ZONE {
        (raw + BEND_DEAD_ZONE) / travel
    } else {
        0.0
    };
    bend.clamp(-1.0, 1.0)
}

/// Longest arpeggiator.
pub const MAX_ARP_NOTES: usize = KEY_COUNT;

/// One instrument's runtime voice decision, before parameter mapping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceDecision {
    pub gate: bool,
    /// MIDI note, or [`Step::REST`] when silent.
    pub note: u8,
    /// Most recent valid note, retained through the release tail.
    pub last_note: u8,
    pub trigger: u32,
    /// The gate was already open when this note arrived. Retained through
    /// the note and its release so AUTO portamento does not snap to pitch.
    pub legato: bool,
}

impl Default for VoiceDecision {
    fn default() -> Self {
        Self {
            gate: false,
            note: Step::REST,
            last_note: Step::REST,
            trigger: 0,
            legato: false,
        }
    }
}

/// Held-key bookkeeping: physical keys, HOLD latch, last-note priority.
#[derive(Clone, Copy, Debug)]
pub struct Keys {
    /// Keys physically down.
    pub physical: ButtonState,
    /// Keys that currently sound (physical, or latched by HOLD).
    pub effective: [bool; KEY_COUNT],
    /// Press order, lowest at the bottom; the top is the last-note priority.
    pub stack: [u8; KEY_COUNT],
    pub stack_len: usize,
    /// Whether HOLD was on at the previous tick.
    pub hold: bool,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            physical: ButtonState::EMPTY,
            effective: [false; KEY_COUNT],
            stack: [0; KEY_COUNT],
            stack_len: 0,
            hold: false,
        }
    }
}

impl Keys {
    fn clear(&mut self) {
        self.effective = [false; KEY_COUNT];
        self.stack_len = 0;
    }

    fn add(&mut self, index: usize) {
        if index >= KEY_COUNT {
            return;
        }
        self.effective[index] = true;
        // Move an existing entry to the top rather than duplicating it.
        let mut write = 0;
        for read in 0..self.stack_len {
            if usize::from(self.stack[read]) != index {
                self.stack[write] = self.stack[read];
                write += 1;
            }
        }
        self.stack_len = write;
        if self.stack_len < KEY_COUNT {
            self.stack[self.stack_len] = index as u8;
            self.stack_len += 1;
        }
    }

    fn remove(&mut self, index: usize) {
        if index >= KEY_COUNT {
            return;
        }
        self.effective[index] = false;
        let mut write = 0;
        for read in 0..self.stack_len {
            if usize::from(self.stack[read]) != index {
                self.stack[write] = self.stack[read];
                write += 1;
            }
        }
        self.stack_len = write;
    }

    /// Last-pressed sounding note, falling back to the lowest sounding key.
    pub fn note(&self) -> Option<usize> {
        if self.stack_len > 0 {
            return Some(usize::from(self.stack[self.stack_len - 1]));
        }
        (0..KEY_COUNT).find(|index| self.effective[*index])
    }

    /// Sounding notes low to high.
    pub fn notes(&self) -> impl Iterator<Item = u8> + '_ {
        (0..KEY_COUNT)
            .filter(move |index| self.effective[*index])
            .map(crate::input::key_midi)
    }

    pub fn count(&self) -> usize {
        self.effective.iter().filter(|on| **on).count()
    }

    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }
}

/// Arpeggiator runtime.
#[derive(Clone, Copy, Debug)]
pub struct Arp {
    /// Phase accumulator for the arp clock, `0..1`.
    pub clock: f32,
    /// Number of arp steps taken.
    pub step: u32,
    /// The note currently sounding, or [`Step::REST`].
    pub note: u8,
    /// Gate ticks remaining.
    pub gate_ticks: u32,
}

impl Default for Arp {
    fn default() -> Self {
        Self {
            clock: 0.0,
            step: 0,
            note: Step::REST,
            gate_ticks: 0,
        }
    }
}

/// Sequencer runtime (the stored data lives in [`crate::sequence`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct Sequencer {
    pub playing: bool,
    /// Record/step cursor, 0..16.
    pub cursor: usize,
    /// Monotonic step counter; tracks wrap at their own lengths.
    pub counter: u64,
    /// Phase within the current step, `0..1`.
    pub phase: f32,
    /// Ticks remaining before an external clock is considered unplugged.
    pub external_ticks: u16,
    /// Sequencer focus key (0..KEY_COUNT), set by the last key press.
    pub focus: usize,
    /// Per-track countdown in control ticks for gates not held by a tie.
    pub gate_ticks: [u32; MAX_VOICES],
    /// Set by each non-tied sequencer onset until a voice decision consumes it.
    pub onsets: [bool; MAX_VOICES],
    /// Per-track note decision.
    pub notes: [u8; MAX_VOICES],
    pub gates: [bool; MAX_VOICES],
    pub steps: [u8; MAX_VOICES],
}

/// Brief player feedback for actions that have no dedicated indicator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelNotice {
    ArpMode(u8),
    ArpOctaves(u8),
    KeyTranspose(i8),
    Saving,
    Saved,
    SaveFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GestureAction {
    None,
    Tap,
    Hold,
}

#[derive(Clone, Copy, Debug, Default)]
struct Gesture {
    held_ticks: u16,
}

impl Gesture {
    fn tick(&mut self, pressed: bool, released: bool, advance: bool) -> GestureAction {
        if pressed {
            if advance && self.held_ticks < LONG_PRESS_TICKS {
                self.held_ticks += 1;
                if self.held_ticks == LONG_PRESS_TICKS {
                    return GestureAction::Hold;
                }
            }
        } else {
            let held = core::mem::take(&mut self.held_ticks);
            if released && held < LONG_PRESS_TICKS {
                return GestureAction::Tap;
            }
        }
        GestureAction::None
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct PhysicalPanel {
    gestures: [Gesture; 3],
    latches: SwitchState,
}

/// Everything derived from user input, and nothing else.
#[derive(Clone, Copy, Debug)]
pub struct State {
    /// Latest panel snapshot.
    pub panel: PanelState,
    pub pressed_edges: ButtonState,
    pub released_edges: ButtonState,

    /// The live bank and the last saved copy (LOAD restores this).
    pub bank: Bank,
    pub saved: Bank,
    /// Incremented whenever patches are replaced (LOAD / instrument select),
    /// so a UI/back-end can resynchronise its knob positions.
    pub parameter_epoch: u32,
    /// Snapshot captured on SAVE. The platform takes it and calls [`Self::complete_save`].
    pub save_requested: Option<Bank>,

    pub selected: usize,
    pub enabled: [bool; MAX_VOICES],

    pub keys: Keys,
    pub arp: Arp,
    pub sequencer: Sequencer,
    /// Sequencer gates held until the next step or external clock timeout.
    sequencer_hold_gate: [bool; MAX_VOICES],

    /// -1 = L, 0 = M, +1 = H.
    pub transpose: i8,
    /// Added semitones from the key-transpose setting.
    pub key_transpose: i8,
    /// Octave switch: +1 at the top throw, 0 in the middle, -1 at the bottom.
    pub octave: i8,
    /// Bender axes, -1.0..=1.0, zero inside [`BEND_DEAD_ZONE`].
    ///
    /// `bend_x` is the thumbstick's H wiper (`POT_BENDX`), which follows
    /// left/right travel and bends pitch; `bend_y` is the V wiper
    /// (`POT_BENDY`), which follows the other axis and bends the filter. The
    /// ADC is scaled as `normalised * 2 - 1` with no inversion, so +1 is the
    /// wiper end nearest that pot's V+ pad (+3V3). That value then goes through
    /// [`bend_axis`], which snaps the centre band to 0.0 and rescales the rest,
    /// so a released stick reads exactly 0.0 even when its wiper rests a few
    /// percent off mid-scale.
    ///
    /// Which physical direction that is comes from the stick's linkage, not
    /// from the footprint, so it is checked at assembly: pushing the stick
    /// right must raise the pitch and pushing it away must open the filter. If
    /// a build has an axis the other way round, the two ends of that pot are
    /// swapped on the footprint (H+/H- or V+/V-), not here.
    pub bend_x: f32,
    pub bend_y: f32,

    /// Per-instrument decision for the current tick.
    pub decisions: [VoiceDecision; MAX_VOICES],

    /// Previous pot positions, for detecting pickup crossings between samples.
    pot_previous_positions: [f32; PARAM_COUNT],
    /// Whether each pot has picked up its parameter since the last patch load.
    pot_armed: [bool; PARAM_COUNT],

    /// The hardware reports raw buttons and has fixed-position mode selectors.
    physical: Option<PhysicalPanel>,
    /// Feedback and its remaining display time. Save feedback takes priority.
    save_notice: Option<(PanelNotice, u16)>,
    setting_notice: Option<(PanelNotice, u16)>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    /// Power-on state, with the factory bank.
    pub fn new() -> Self {
        Self::with_bank(Bank::factory())
    }

    /// Power-on state for a virtual panel, whose controls can follow recall.
    pub fn with_bank(bank: Bank) -> Self {
        // The stored globals are `0..=2` / `0..=11`; the live state uses
        // `-1..=1` / semitones, so translate once here.
        let transpose = bank.global.transpose.min(2) as i8 - 1;
        let key_transpose = (bank.global.key_transpose % 12) as i8;
        let mut state = Self {
            panel: PanelState::new(),
            pressed_edges: ButtonState::EMPTY,
            released_edges: ButtonState::EMPTY,
            bank,
            saved: bank,
            parameter_epoch: 0,
            save_requested: None,
            selected: 0,
            enabled: [true; MAX_VOICES],
            keys: Keys::default(),
            arp: Arp::default(),
            sequencer: Sequencer::default(),
            sequencer_hold_gate: [false; MAX_VOICES],
            transpose,
            key_transpose,
            octave: 0,
            bend_x: 0.0,
            bend_y: 0.0,
            decisions: [VoiceDecision::default(); MAX_VOICES],
            pot_previous_positions: [0.0; PARAM_COUNT],
            pot_armed: [false; PARAM_COUNT],
            physical: None,
            save_notice: None,
            setting_notice: None,
        };
        state.sequencer.notes.fill(Step::REST);
        state.sequencer.cursor = 0;
        state.sequencer.focus = 0;
        state.sync_pots_disarmed();
        state
    }

    /// Power-on state for the fixed physical panel.
    pub fn with_physical_bank(bank: Bank) -> Self {
        let mut state = Self::with_bank(bank);
        state.physical = Some(PhysicalPanel::default());
        state
    }

    /// Brief feedback suitable for the onboard display.
    pub fn panel_notice(&self) -> Option<PanelNotice> {
        self.save_notice
            .or(self.setting_notice)
            .map(|(notice, _)| notice)
    }

    fn post_notice(&mut self, notice: PanelNotice) {
        let slot = match notice {
            PanelNotice::Saving | PanelNotice::Saved | PanelNotice::SaveFailed => {
                &mut self.save_notice
            }
            _ => &mut self.setting_notice,
        };
        *slot = Some((notice, NOTICE_TICKS));
    }

    fn age_panel_notice(&mut self) {
        // Keep the save result readable, without losing a setting changed
        // while it was displayed. Age only the notice that is visible.
        let slot = if self.save_notice.is_some() {
            &mut self.save_notice
        } else {
            &mut self.setting_notice
        };
        if let Some((_, remaining)) = slot {
            *remaining -= 1;
            if *remaining == 0 {
                *slot = None;
            }
        }
    }

    /// Only successful persistence changes what LOAD can recall.
    pub fn complete_save(&mut self, bank: Bank, ok: bool) {
        if ok {
            self.saved = bank;
            self.post_notice(PanelNotice::Saved);
        } else {
            self.post_notice(PanelNotice::SaveFailed);
        }
    }

    /// Index of the patch currently edited by the physical panel.
    pub fn patch(&self) -> &Patch {
        &self.bank.patches[self.selected]
    }

    /// Disarm every pot. Called when the loaded patch changes, so the physical
    /// pot position does not immediately overwrite a recalled patch.
    fn sync_pots_disarmed(&mut self) {
        for (index, param) in ParamId::ALL.into_iter().enumerate() {
            let knob = KnobId::from_param(param);
            self.pot_previous_positions[index] = self.panel.knobs.normalized(knob);
            self.pot_armed[index] = false;
        }
    }

    /// Disarm takeover using the supplied panel snapshot (e.g. after the
    /// simulator has moved its virtual knobs to a recalled patch).
    pub fn note_panel_synced(&mut self, panel: PanelState) {
        self.panel = panel;
        self.sync_pots_disarmed();
    }

    /// Accept an intentional virtual pot edit at the next tick without the
    /// physical pickup requirement. The tick still reads the panel position.
    #[cfg(feature = "sim")]
    pub(crate) fn arm_virtual_pot(&mut self, param: ParamId) {
        self.pot_armed[param.index()] = true;
    }

    /// Fold one panel snapshot into the state and advance time by `dt` seconds.
    ///
    /// `dt` is normally `1.0 / CONTROL_RATE`. Keeping it explicit lets tests
    /// step the sequencer deterministically without real time.
    pub fn tick(&mut self, panel: PanelState, dt: f32) {
        if dt > 0.0 {
            self.age_panel_notice();
        }

        // --- edges ---------------------------------------------------------
        let now_keys = panel.buttons.bits();
        let previous_keys = self.panel.buttons.bits();
        self.pressed_edges = ButtonState::from_bits(now_keys & !previous_keys);
        self.released_edges = ButtonState::from_bits(!now_keys & previous_keys);
        self.panel = panel;
        self.update_physical_gestures(dt > 0.0);

        // One instrument; it is always enabled.
        self.enabled = [true; MAX_VOICES];
        let arp_enabled = self.panel.switches.is_on(SwitchId::ArpEnabled);
        let hold = self.panel.switches.is_on(SwitchId::Hold);

        // --- keys and HOLD -------------------------------------------------
        let physical_was_empty = self.keys.physical.key_indices().next().is_none();
        self.keys.hold = hold;
        if !hold {
            // HOLD off: `effective` mirrors the physical keys. Reconcile it
            // without clearing the stack — re-adding every held key in id
            // order each tick would destroy last-note priority, which is the
            // whole point of the stack.
            for (index, key) in ButtonId::ALL.iter().take(KEY_COUNT).enumerate() {
                if self.keys.effective[index] && !panel.buttons.is_pressed(*key) {
                    self.keys.remove(index);
                }
            }
            for index in panel.buttons.key_indices() {
                if !self.keys.effective[index] {
                    self.keys.add(index);
                }
            }
        }
        let mut saw_press = false;
        for key in self.pressed_edges.keys() {
            if let Some(index) = key.key_index() {
                self.sequencer.focus = index;
                if hold && physical_was_empty && !saw_press {
                    // A new chord after everything was released: start fresh.
                    self.keys.clear();
                }
                saw_press = true;
                self.keys.add(index);
            }
        }
        self.keys.physical = panel.buttons;

        // --- performance buttons -------------------------------------------
        let pressed_edges = self.pressed_edges;
        let mut defer_sequence_onset = false;
        for button in pressed_edges.pressed() {
            match button {
                ButtonId::Load => {
                    self.load_saved();
                    defer_sequence_onset = true;
                }
                ButtonId::Play => {
                    self.sequencer.playing = !self.sequencer.playing;
                    if self.sequencer.playing {
                        self.sequencer.counter = 0;
                        self.sequencer.phase = 0.0;
                        self.release_sequencer();
                        self.sequencer.steps.fill(0);
                    }
                }
                ButtonId::SeqClear => {
                    self.clear_sequence();
                    defer_sequence_onset = true;
                }
                ButtonId::Transpose if self.physical.is_none() => self.cycle_transpose(),
                _ => {}
            }
            if let Some(step) = button.step_index() {
                self.toggle_step(step);
            }
        }

        // Keep persisted globals in step with the live performance state after
        // processing button and long-press changes.
        self.bank.global.transpose = (self.transpose + 1) as u8;
        self.bank.global.key_transpose = self.key_transpose.rem_euclid(12) as u8;

        // --- patch knobs (soft takeover) -----------------------------------
        self.update_pots();
        // Positive is towards the H+/V+ pads (see the `bend_x` field docs).
        self.bend_x = bend_axis(panel.knobs.normalized(KnobId::BendX));
        self.bend_y = bend_axis(panel.knobs.normalized(KnobId::BendY));
        self.bank.global.master_volume = panel.knobs.normalized(KnobId::Master).clamp(0.0, 1.0);
        self.bank.global.bpm =
            BPM_MIN + panel.knobs.normalized(KnobId::Bpm).clamp(0.0, 1.0) * (BPM_MAX - BPM_MIN);

        // Capture after all current-tick edits, but leave the last saved bank
        // untouched until the platform confirms the write.
        if pressed_edges.is_pressed(ButtonId::Save) {
            self.save_requested = Some(self.bank);
            self.post_notice(PanelNotice::Saving);
        }

        // Octave is a three-position switch, not two momentary buttons. Its top
        // throw is OctaveUp (SW66 pad 4) and its bottom throw is OctaveDown
        // (pad 1); the centre is unconnected, so both matrix lines read open.
        let up = panel.buttons.is_pressed(ButtonId::OctaveUp);
        let down = panel.buttons.is_pressed(ButtonId::OctaveDown);
        self.octave = match (up, down) {
            (true, false) => 1,
            (false, true) => -1,
            _ => 0,
        };

        // --- clocks --------------------------------------------------------
        let clock_hz = self.clock_hz();
        self.advance_sequencer(dt, clock_hz, defer_sequence_onset);
        self.advance_arp(dt, clock_hz, arp_enabled);

        // --- per-instrument decisions --------------------------------------
        let live_note = self.keys.note();
        let live_gate = live_note.is_some();
        let arp_active = arp_enabled && live_gate;
        for i in 0..MAX_VOICES {
            let previous = self.decisions[i];
            let mut decision = VoiceDecision {
                gate: false,
                note: Step::REST,
                last_note: previous.last_note,
                trigger: previous.trigger,
                legato: previous.legato,
            };

            let seq_gate = self.sequencer.playing && self.enabled[i] && self.sequencer.gates[i];
            let seq_note = self.sequencer.notes[i];
            let mut from_sequencer = false;

            if i == self.selected && arp_active {
                decision.gate = self.arp.note != Step::REST && self.arp.gate_ticks > 0;
                decision.note = self.arp.note;
            } else if i == self.selected && live_gate {
                decision.gate = true;
                decision.note = crate::input::key_midi(live_note.unwrap_or(0));
            } else if seq_gate {
                decision.gate = true;
                decision.note = seq_note;
                from_sequencer = true;
            }

            if decision.note != Step::REST {
                decision.last_note = decision.note;
            }
            let repeated_onset = from_sequencer && self.sequencer.onsets[i];
            let changed_note = decision.note != previous.note || repeated_onset;
            if changed_note {
                decision.trigger = previous.trigger.wrapping_add(1);
            }
            if decision.gate && (changed_note || !previous.gate) {
                decision.legato = previous.gate;
            }
            self.sequencer.onsets[i] = false;
            self.decisions[i] = decision;
        }
    }

    /// Convenience for tests and callers that tick at the nominal rate.
    pub fn update(&mut self, panel: PanelState) {
        self.tick(panel, 1.0 / CONTROL_RATE);
    }

    fn cycle_transpose(&mut self) {
        self.transpose = if self.transpose < 1 {
            self.transpose + 1
        } else {
            -1
        };
    }

    fn update_physical_gestures(&mut self, advance: bool) {
        let Some(physical) = &mut self.physical else {
            return;
        };
        let buttons = [ButtonId::Arp, ButtonId::Hold, ButtonId::Transpose];
        let [arp, hold, transpose] = core::array::from_fn(|i| {
            physical.gestures[i].tick(
                self.panel.buttons.is_pressed(buttons[i]),
                self.released_edges.is_pressed(buttons[i]),
                advance,
            )
        });
        for (action, switch) in [(arp, SwitchId::ArpEnabled), (hold, SwitchId::Hold)] {
            if action == GestureAction::Tap {
                physical.latches.toggle(switch);
            }
            self.panel
                .switches
                .set_on(switch, physical.latches.is_on(switch));
        }
        if arp == GestureAction::Hold {
            self.bank.global.arp_mode = (self.bank.global.arp_mode + 1) % 4;
            self.post_notice(PanelNotice::ArpMode(self.bank.global.arp_mode));
        }
        if hold == GestureAction::Hold {
            self.bank.global.arp_octaves = self.bank.global.arp_octaves % 4 + 1;
            self.post_notice(PanelNotice::ArpOctaves(self.bank.global.arp_octaves));
        }
        match transpose {
            GestureAction::None => {}
            GestureAction::Tap => self.cycle_transpose(),
            GestureAction::Hold => {
                self.key_transpose = (self.key_transpose + 1) % 12;
                self.post_notice(PanelNotice::KeyTranspose(self.key_transpose));
            }
        }
    }

    /// Restore the last saved bank.
    fn load_saved(&mut self) {
        self.release_sequencer();
        self.setting_notice = None;
        self.bank = self.saved;
        self.transpose = self.bank.global.transpose.min(2) as i8 - 1;
        self.key_transpose = (self.bank.global.key_transpose % 12) as i8;
        self.parameter_epoch = self.parameter_epoch.wrapping_add(1);
        self.sync_pots_disarmed();
    }

    /// Toggle the focused key at one of the 16 steps.
    pub fn toggle_step(&mut self, step: usize) {
        let step = step.min(STEP_BUTTONS - 1);
        let sequence = &mut self.bank.sequences[0];
        // On hardware these slots are dark and cannot be brought into the
        // loop. Don't let someone overwrite a note they can't see or hear.
        if self.physical.is_some() && step >= sequence.loop_len() {
            return;
        }
        self.sequencer.cursor = step;
        let key = crate::input::key_midi(self.sequencer.focus);
        if sequence.get(step).note == key {
            sequence.set_rest(step);
        } else {
            sequence.set_note(step, key);
        }
    }

    /// Clear all step selections.
    pub fn clear_sequence(&mut self) {
        self.bank.sequences[0].clear();
        self.release_sequencer();
    }

    /// Release only the sequencer. The voice envelope and live keys remain intact.
    fn release_sequencer(&mut self) {
        self.sequencer.gate_ticks.fill(0);
        self.sequencer_hold_gate.fill(false);
        self.sequencer.onsets.fill(false);
        self.sequencer.gates.fill(false);
        self.sequencer.notes.fill(Step::REST);
    }

    /// Physical sliders only take over once they reach the recalled value.
    fn update_pots(&mut self) {
        for (index, param) in ParamId::ALL.into_iter().enumerate() {
            let knob = KnobId::from_param(param);
            let position = self.panel.knobs.normalized(knob);
            let patch = &mut self.bank.patches[self.selected];
            if self.physical.is_some()
                && let Curve::Detent(count) = param.spec().curve
            {
                // A latching selector must agree with the panel, not recall.
                let detent = param.detent(position) as f32;
                patch.set(param, detent / f32::from(count.saturating_sub(1).max(1)));
                continue;
            }
            let previous = self.pot_previous_positions[index];
            self.pot_previous_positions[index] = position;
            if !self.pot_armed[index] && position != previous {
                let target = patch.get(param);
                self.pot_armed[index] = target >= position.min(previous) - PICKUP_TOLERANCE
                    && target <= position.max(previous) + PICKUP_TOLERANCE;
            }
            if self.pot_armed[index] {
                patch.set(param, position);
            }
        }
    }

    /// Sequencer/arp clock in steps per second: the global BPM (40..240) times
    /// the global division.
    pub fn clock_hz(&self) -> f32 {
        (self.bank.global.bpm / 60.0) * f32::from(self.bank.global.seq_division)
    }

    /// Apply captured external clock/reset edges before the next control tick.
    /// One clock edge is one step; `period_ticks == 0` uses the internal step
    /// period until an external period is known. The clock edge suspends the
    /// internal sequencer phase until the external clock times out.
    pub fn external_sync(&mut self, clock_edges: u32, reset_edges: u32, period_ticks: u32) {
        if clock_edges > 0 {
            self.sequencer.external_ticks = EXTERNAL_TIMEOUT_TICKS;
        }
        if reset_edges > 0 {
            self.sequencer.counter = 0;
            self.sequencer.phase = 0.0;
            self.release_sequencer();
            self.sequencer.steps.fill(0);
        }
        if !self.sequencer.playing || clock_edges == 0 {
            return;
        }
        let ticks_per_step = if period_ticks == 0 {
            (CONTROL_RATE / self.clock_hz()).max(1.0)
        } else {
            period_ticks as f32
        };
        for _ in 0..clock_edges {
            let step_number = self.sequencer.counter;
            self.sequencer.counter = self.sequencer.counter.wrapping_add(1);
            self.emit_sequencer_step(step_number, ticks_per_step);
        }
    }

    fn advance_sequencer(&mut self, dt: f32, clock_hz: f32, defer_onset: bool) {
        // Decay gates with real time, even when stopped, so a stop is
        // click-free. A zero-dt tick only processes edges and must not shorten
        // an in-flight gate.
        if dt > 0.0 {
            let external_expired = self.sequencer.external_ticks == 1;
            self.sequencer.external_ticks = self.sequencer.external_ticks.saturating_sub(1);
            for i in 0..MAX_VOICES {
                if self.sequencer_hold_gate[i] {
                    if external_expired || !self.sequencer.playing {
                        self.sequencer_hold_gate[i] = false;
                        self.sequencer.gates[i] = false;
                    }
                } else if !self.sequencer.onsets[i] && self.sequencer.gate_ticks[i] > 0 {
                    // An external onset arrived before this tick. Don't decay
                    // it until the voice decision has seen its first tick.
                    self.sequencer.gate_ticks[i] -= 1;
                    if self.sequencer.gate_ticks[i] == 0 {
                        self.sequencer.gates[i] = false;
                    }
                }
            }
        }
        if self.sequencer.external_ticks > 0 {
            self.sequencer.phase = 0.0;
            return;
        }
        if !self.sequencer.playing || dt <= 0.0 || clock_hz <= 0.0 {
            return;
        }

        let ticks_per_step = (CONTROL_RATE / clock_hz).max(1.0);
        self.sequencer.phase += clock_hz * dt;
        // If LOAD coincides with a step boundary, give the envelope one
        // gate-off tick before emitting the recalled note. Keep the phase
        // debt so the following steps don't drift.
        if defer_onset || self.sequencer.phase < 1.0 {
            return;
        }
        self.sequencer.phase -= libm::floorf(self.sequencer.phase);
        let step_number = self.sequencer.counter;
        self.sequencer.counter = self.sequencer.counter.wrapping_add(1);
        self.emit_sequencer_step(step_number, ticks_per_step);
    }

    fn emit_sequencer_step(&mut self, step_number: u64, ticks_per_step: f32) {
        for i in 0..MAX_VOICES {
            if !self.enabled[i] {
                continue;
            }
            let sequence = self.bank.sequences[i];
            let len = sequence.loop_len();
            let index = (step_number as usize) % len;
            let step = sequence.get(index);
            self.sequencer.steps[i] = index as u8;

            if step.is_rest() {
                self.sequencer.notes[i] = Step::REST;
                self.sequencer.gates[i] = false;
                self.sequencer.gate_ticks[i] = 0;
                self.sequencer_hold_gate[i] = false;
                continue;
            }

            if step.tie() && self.sequencer.gates[i] {
                // Hold the previous note through this step.
            } else {
                self.sequencer.notes[i] = step.note;
                self.sequencer.onsets[i] = true;
            }
            self.sequencer.gates[i] = true;
            // Hold through the actual step boundary, not an estimate: the
            // internal phase can take a fractional number of ticks to wrap,
            // and external edges can arrive later than the previous period.
            let next = sequence.get((index + 1) % len);
            self.sequencer_hold_gate[i] = step.tie() || (next.tie() && !next.is_rest());
            self.sequencer.gate_ticks[i] = if self.sequencer_hold_gate[i] {
                0
            } else {
                (ticks_per_step * sequence.gate.clamp(0.05, 1.0)).max(1.0) as u32
            };
        }
    }

    fn advance_arp(&mut self, dt: f32, clock_hz: f32, enabled: bool) {
        if !enabled || self.keys.is_empty() || clock_hz <= 0.0 {
            self.arp = Arp::default();
            return;
        }

        // First note of a new chord is immediate. Only later notes wait for
        // the arp clock, and its phase is reset when the arp goes idle.
        if self.arp.note != Step::REST {
            if dt > 0.0 {
                self.arp.gate_ticks = self.arp.gate_ticks.saturating_sub(1);
            }
            self.arp.clock += clock_hz * dt;
            if self.arp.clock < 1.0 {
                return;
            }
            self.arp.clock -= libm::floorf(self.arp.clock);
        }

        let mut chord = [0u8; MAX_ARP_NOTES];
        let mut count = 0;
        for (slot, note) in chord.iter_mut().zip(self.keys.notes()) {
            *slot = note;
            count += 1;
        }
        self.arp.note = arp_note(
            &chord[..count],
            self.arp.step,
            self.bank.global.arp_mode,
            self.bank.global.arp_octaves,
        );
        self.arp.step = self.arp.step.wrapping_add(1);
        let ticks = (CONTROL_RATE / clock_hz).max(1.0);
        self.arp.gate_ticks = (ticks * 0.7).max(1.0) as u32;
    }
}

/// Pick one arp note from the chord according to the global mode and range.
pub fn arp_note(chord: &[u8], step: u32, mode: u8, octaves: u8) -> u8 {
    let n = chord.len();
    if n == 0 {
        return Step::REST;
    }
    let octaves = octaves.clamp(1, 4) as usize;
    let total = n * octaves;
    let s = step as usize;
    let (index, octave) = match mode {
        // DOWN
        1 => {
            let i = s % total;
            (n - 1 - (i % n), octaves - 1 - (i / n))
        }
        // UP/DOWN: a ping-pong over the whole range, endpoints not repeated.
        2 => {
            if total <= 1 {
                (0, 0)
            } else {
                let period = 2 * total - 2;
                let i = s % period;
                if i < total {
                    (i % n, i / n)
                } else {
                    let back = period - i;
                    (back % n, back / n)
                }
            }
        }
        // RANDOM
        3 => {
            let mut rng = 0x9e37_79b9u32 ^ (step.wrapping_mul(0x85eb_ca6b));
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let i = (rng as usize) % total;
            (i % n, i / n)
        }
        // UP
        _ => {
            let i = s % total;
            (i % n, i / n)
        }
    };
    chord[index]
        .saturating_add((octave as u8).saturating_mul(12))
        .min(127)
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    extern crate std;

    use super::*;
    use crate::input::{PanelState, SwitchId, key_midi};
    use crate::output::OutputState;

    fn panel_with_keys(keys: &[usize]) -> PanelState {
        let mut panel = PanelState::new();
        for key in keys {
            panel
                .buttons
                .set_pressed(ButtonId::from_index(*key).unwrap(), true);
        }
        panel
    }

    fn press(state: &mut State, panel: &mut PanelState, button: ButtonId) {
        panel.buttons.set_pressed(button, true);
        state.tick(*panel, 0.001);
        panel.buttons.set_pressed(button, false);
        state.tick(*panel, 0.001);
    }

    /// A bend value from a raw -1..=1 wiper offset, so the dead-zone tests
    /// read in the same units as `BEND_DEAD_ZONE`.
    fn bend_at(raw: f32) -> f32 {
        bend_axis((raw + 1.0) * 0.5)
    }

    #[test]
    fn a_released_bender_reads_exactly_zero() {
        // The stick self-centres, but the wiper can rest a few percent off
        // mid-scale; everything inside the band has to read 0.0.
        for raw in [
            0.0,
            BEND_DEAD_ZONE * 0.5,
            -BEND_DEAD_ZONE * 0.5,
            BEND_DEAD_ZONE * 0.9,
            -BEND_DEAD_ZONE * 0.9,
        ] {
            assert_eq!(bend_at(raw), 0.0, "raw {raw}");
        }
    }

    #[test]
    fn the_bender_still_reaches_full_deflection() {
        assert_eq!(bend_at(1.0), 1.0);
        assert_eq!(bend_at(-1.0), -1.0);
        // Just outside the band the bend starts from zero, same direction.
        let up = bend_at(BEND_DEAD_ZONE * 1.01);
        let down = bend_at(-BEND_DEAD_ZONE * 1.01);
        assert!(up > 0.0 && up < 0.01, "up {up}");
        assert!(down < 0.0 && down > -0.01, "down {down}");
    }

    #[test]
    fn the_bender_is_monotonic_and_symmetric() {
        let mut last = -2.0;
        for step in 0..=200 {
            let raw = step as f32 / 100.0 - 1.0;
            let bend = bend_at(raw);
            assert!(bend >= last, "not monotonic at raw {raw}");
            assert!(
                (bend_at(-raw) + bend).abs() < 1e-6,
                "not symmetric at raw {raw}"
            );
            last = bend;
        }
    }

    #[test]
    fn the_panel_bend_axes_go_through_the_dead_zone() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        // A wiper resting a little off the mechanical centre is still zero.
        panel
            .knobs
            .set_normalized(KnobId::BendX, 0.5 + BEND_DEAD_ZONE * 0.25);
        state.tick(panel, 0.001);
        assert_eq!(state.bend_x, 0.0);
        assert_eq!(state.bend_y, 0.0);

        // Full deflection still bends, and in the sign the field docs promise.
        panel.knobs.set_normalized(KnobId::BendX, 1.0);
        state.tick(panel, 0.001);
        assert_eq!(state.bend_x, 1.0);
    }

    #[test]
    fn a_resting_panel_is_silent_and_edits_instrument_one() {
        let mut state = State::with_bank(Bank::factory());
        state.update(PanelState::new());
        assert_eq!(state.selected, 0);
        assert!(state.keys.is_empty());
        assert!(!state.sequencer.playing);
        assert!(state.decisions.iter().all(|d| !d.gate));
        assert_eq!(state.patch(), &state.bank.patches[0]);
    }

    #[test]
    fn the_last_key_pressed_wins_and_release_falls_back() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        let key0 = ButtonId::Key0;
        let key7 = ButtonId::Key7;

        panel.buttons.set_pressed(key0, true);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.note(), Some(0));
        assert_eq!(state.decisions[0].note, key_midi(0));
        assert!(state.decisions[0].gate);

        panel.buttons.set_pressed(key7, true);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.note(), Some(7));
        assert_eq!(state.decisions[0].note, key_midi(7));
        assert!(state.decisions[0].trigger > 1);

        panel.buttons.set_pressed(key7, false);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.note(), Some(0));
        assert_eq!(state.decisions[0].note, key_midi(0));
    }

    #[test]
    fn auto_portamento_persists_through_a_legato_note_and_its_release() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = panel_with_keys(&[0]);
        let patch = &mut state.bank.patches[0];
        patch.set(ParamId::PortaMode, 0.0); // AUTO
        patch.set(ParamId::Portamento, 0.5);
        state.update(panel);
        assert_eq!(OutputState::derive(&state).voices[0].glide_s, 0.0);

        panel.buttons.set_pressed(ButtonId::Key7, true);
        for _ in 0..4 {
            state.update(panel);
            assert!(OutputState::derive(&state).voices[0].glide_s > 0.0);
        }
        panel.buttons.set_pressed(ButtonId::Key0, false);
        panel.buttons.set_pressed(ButtonId::Key7, false);
        for _ in 0..4 {
            state.update(panel);
            let voice = OutputState::derive(&state).voices[0];
            assert!(!voice.gate);
            assert!(voice.glide_s > 0.0, "release must not snap the pitch");
        }
        panel.buttons.set_pressed(ButtonId::Key7, true);
        state.update(panel);
        assert_eq!(OutputState::derive(&state).voices[0].glide_s, 0.0);
    }

    #[test]
    fn last_note_priority_survives_extra_ticks() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();

        // Higher key first, then a lower one: the lower key is the last note
        // and must keep winning for as long as both are held.
        panel.buttons.set_pressed(ButtonId::Key7, true);
        state.tick(panel, 0.001);
        panel.buttons.set_pressed(ButtonId::Key0, true);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.note(), Some(0));

        for _ in 0..4 {
            state.tick(panel, 0.001);
            assert_eq!(state.keys.note(), Some(0), "stack order must be stable");
        }

        // Releasing the last note falls back to the still-held higher key.
        panel.buttons.set_pressed(ButtonId::Key0, false);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.note(), Some(7));
        assert_eq!(state.decisions[0].note, key_midi(7));
    }

    #[test]
    fn hold_latches_and_a_new_chord_replaces_it() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        panel.switches.set_on(SwitchId::Hold, true);
        panel.buttons.set_pressed(ButtonId::Key0, true);
        panel.buttons.set_pressed(ButtonId::Key4, true);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.count(), 2);

        // Release everything: the latch stays.
        panel.buttons.set_pressed(ButtonId::Key0, false);
        panel.buttons.set_pressed(ButtonId::Key4, false);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.count(), 2);
        assert_eq!(state.decisions[0].note, key_midi(4));

        // A new key after a full release starts a new chord.
        panel.buttons.set_pressed(ButtonId::Key9, true);
        state.tick(panel, 0.001);
        assert_eq!(state.keys.count(), 1);
        assert_eq!(state.keys.note(), Some(9));

        // Turning HOLD off falls back to the physical keys (none, once released).
        panel.buttons.set_pressed(ButtonId::Key9, false);
        panel.switches.set_on(SwitchId::Hold, false);
        state.tick(panel, 0.001);
        assert!(state.keys.is_empty());
        assert_eq!(
            state.keys.note(),
            None,
            "latched note must not survive HOLD off"
        );
    }

    #[test]
    fn a_zero_dt_tick_does_not_shorten_gates() {
        let mut state = State::with_bank(Bank::factory());
        state.sequencer.gates[0] = true;
        state.sequencer.gate_ticks[0] = 5;
        state.tick(PanelState::new(), 0.0);
        assert_eq!(state.sequencer.gate_ticks[0], 5);
        state.tick(PanelState::new(), 0.001);
        assert_eq!(state.sequencer.gate_ticks[0], 4);
    }

    #[test]
    fn save_and_load_round_trip_the_bank_through_the_buttons() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        state.tick(panel, 0.001);

        state.bank.patches[0].set(ParamId::Cutoff, 0.123);
        press(&mut state, &mut panel, ButtonId::Save);
        let requested = state.save_requested.take().unwrap();
        assert_ne!(state.saved.patches[0].get(ParamId::Cutoff), 0.123);
        state.complete_save(requested, true);
        assert_eq!(state.saved.patches[0].get(ParamId::Cutoff), 0.123);

        state.bank.patches[0].set(ParamId::Cutoff, 0.5);
        press(&mut state, &mut panel, ButtonId::Load);
        assert_eq!(state.bank.patches[0].get(ParamId::Cutoff), 0.123);
        assert_eq!(state.parameter_epoch, 1);
    }

    #[test]
    fn physical_slider_picks_up_only_when_it_reaches_the_recalled_value() {
        let mut state = State::with_physical_bank(Bank::factory());
        let mut panel = PanelState::new();
        state.saved.patches[0].set(ParamId::Cutoff, 0.8);
        panel.knobs.set_normalized(KnobId::Cutoff, 0.1);
        state.note_panel_synced(panel);

        press(&mut state, &mut panel, ButtonId::Load);
        for position in [0.12, 0.20, 0.50, 0.79] {
            panel.knobs.set_normalized(KnobId::Cutoff, position);
            state.update(panel);
            assert_eq!(state.patch().get(ParamId::Cutoff), 0.8);
        }
        // Cross even if no sample landed within the ADC tolerance.
        panel.knobs.set_normalized(KnobId::Cutoff, 0.81);
        state.update(panel);
        assert_eq!(state.patch().get(ParamId::Cutoff), 0.81);
        panel.knobs.set_normalized(KnobId::Cutoff, 0.45);
        state.update(panel);
        assert_eq!(state.patch().get(ParamId::Cutoff), 0.45);

        press(&mut state, &mut panel, ButtonId::Load);
        assert_eq!(
            state.patch().get(ParamId::Cutoff),
            0.8,
            "LOAD disarms again"
        );
    }

    #[test]
    fn physical_selectors_and_globals_follow_the_panel_even_on_load() {
        let mut state = State::with_physical_bank(Bank::factory());
        let mut panel = PanelState::new();
        assert_eq!(state.saved.patches[0].detent(ParamId::PwmMode), 0);
        panel.knobs.set_normalized(KnobId::PwmMode, 0.98);
        panel.knobs.set_normalized(KnobId::Master, 0.25);
        panel.knobs.set_normalized(KnobId::Bpm, 0.75);
        state.note_panel_synced(panel);
        state.update(panel);
        assert_eq!(state.patch().detent(ParamId::PwmMode), 2);

        press(&mut state, &mut panel, ButtonId::Load);
        assert_eq!(state.patch().detent(ParamId::PwmMode), 2);
        assert_eq!(state.bank.global.master_volume, 0.25);
        assert_eq!(state.bank.global.bpm, 190.0);
        panel.knobs.set_normalized(KnobId::PwmMode, 0.51);
        state.update(panel);
        assert_eq!(state.patch().detent(ParamId::PwmMode), 1);
    }

    #[cfg(feature = "sim")]
    #[test]
    fn a_virtual_pot_edit_bypasses_pickup() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        let cutoff = state.patch().get(ParamId::Cutoff);
        panel.knobs.set_normalized(KnobId::Cutoff, 0.0);
        state.note_panel_synced(panel);

        let position = 0.001;
        panel.knobs.set_normalized(KnobId::Cutoff, position);
        state.tick(panel, 0.0);
        assert_eq!(state.patch().get(ParamId::Cutoff), cutoff);

        state.arm_virtual_pot(ParamId::Cutoff);
        state.tick(panel, 0.0);
        assert_eq!(state.patch().get(ParamId::Cutoff), position);
    }

    #[test]
    fn save_captures_edits_from_the_same_tick_without_recalling_them_yet() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        let saved = state.saved;
        panel
            .knobs
            .set_normalized(KnobId::Cutoff, state.patch().get(ParamId::Cutoff));
        state.note_panel_synced(panel);
        state.update(panel);

        panel.knobs.set_normalized(KnobId::Cutoff, 0.123);
        panel.buttons.set_pressed(ButtonId::Save, true);
        state.update(panel);

        let requested = state.save_requested.take().unwrap();
        assert_eq!(requested.patches[0].get(ParamId::Cutoff), 0.123);
        assert_eq!(requested, state.bank);
        assert_eq!(state.saved, saved);
        assert_eq!(state.panel_notice(), Some(PanelNotice::Saving));

        state.complete_save(requested, false);
        assert_eq!(state.panel_notice(), Some(PanelNotice::SaveFailed));
        press(&mut state, &mut panel, ButtonId::Load);
        assert_eq!(state.patch(), &saved.patches[0]);

        state.complete_save(requested, true);
        assert_eq!(state.panel_notice(), Some(PanelNotice::Saved));
        assert_eq!(state.saved, requested);
    }

    #[test]
    fn save_result_has_priority_over_a_setting_notice_and_survives_load() {
        let mut state = State::with_physical_bank(Bank::factory());
        let mut panel = PanelState::new();
        state.complete_save(state.bank, false);
        hold_long(&mut state, &mut panel, ButtonId::Arp);
        assert_eq!(state.panel_notice(), Some(PanelNotice::SaveFailed));
        for _ in 0..NOTICE_TICKS {
            state.update(panel);
        }
        assert_eq!(state.panel_notice(), Some(PanelNotice::ArpMode(1)));

        state.complete_save(state.saved, true);
        press(&mut state, &mut panel, ButtonId::Load);
        assert_eq!(state.panel_notice(), Some(PanelNotice::Saved));
        for _ in 0..NOTICE_TICKS {
            state.update(panel);
        }
        assert_eq!(state.bank.global.arp_mode, 0);
        assert_eq!(
            state.panel_notice(),
            None,
            "LOAD invalidates the old setting notice"
        );
    }

    #[test]
    fn save_and_load_round_trip_transpose_and_key_transpose() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        state.tick(panel, 0.001);

        state.transpose = -1;
        state.key_transpose = 7;
        state.tick(panel, 0.001);
        press(&mut state, &mut panel, ButtonId::Save);
        let requested = state.save_requested.take().unwrap();
        state.complete_save(requested, true);
        assert_eq!(state.saved.global.transpose, 0, "L");
        assert_eq!(state.saved.global.key_transpose, 7);

        // Change the live values, then LOAD restores the saved ones.
        state.transpose = 1;
        state.key_transpose = 3;
        state.tick(panel, 0.001);
        press(&mut state, &mut panel, ButtonId::Load);
        assert_eq!(state.transpose, -1);
        assert_eq!(state.key_transpose, 7);
        assert_eq!(OutputState::derive(&state).transpose, -1);
    }

    #[test]
    fn one_sequence_runs_at_the_global_bpm() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = PanelState::new();
        state.bank.global.bpm = 150.0;
        panel
            .knobs
            .set_normalized(KnobId::Bpm, (150.0 - 40.0) / 200.0);
        state.bank.global.seq_division = 4;
        press(&mut state, &mut panel, ButtonId::Play);
        assert!(state.sequencer.playing);

        for _ in 0..120 {
            state.tick(panel, 0.001);
        }
        assert_eq!(state.sequencer.counter, 1);
        assert_eq!(state.sequencer.notes[0], 41);
        assert!(state.decisions[0].gate);
    }

    #[test]
    fn external_clock_starts_at_step_zero_and_resets() {
        let mut state = State::with_bank(Bank::blank());
        let mut panel = PanelState::new();
        state.bank.sequences[0].set_note(0, 60);
        state.bank.sequences[0].set_note(1, 61);
        press(&mut state, &mut panel, ButtonId::Play);
        assert!(state.sequencer.playing);

        state.external_sync(0, 1, 125);
        assert_eq!(state.sequencer.counter, 0);
        assert_eq!(state.sequencer.notes[0], Step::REST);
        assert_eq!(
            state.sequencer.external_ticks, 0,
            "reset alone must not pause the internal clock"
        );

        state.external_sync(1, 0, 125);
        assert_eq!(state.sequencer.counter, 1);
        assert_eq!(state.sequencer.steps[0], 0);
        assert_eq!(state.sequencer.notes[0], 60);

        state.external_sync(1, 0, 125);
        assert_eq!(state.sequencer.counter, 2);
        assert_eq!(state.sequencer.steps[0], 1);
        assert_eq!(state.sequencer.notes[0], 61);
    }

    #[test]
    fn an_unknown_external_period_uses_the_internal_step_duration() {
        let mut state = State::with_bank(Bank::blank());
        let mut panel = PanelState::new();
        panel.knobs.set_normalized(KnobId::Bpm, 0.4); // 120 BPM
        state.bank.global.seq_division = 4;
        state.bank.sequences[0].set_note(0, 60);
        state.bank.sequences[0].gate = 0.5;
        press(&mut state, &mut panel, ButtonId::Play);

        state.external_sync(1, 0, 0);
        for _ in 0..62 {
            state.update(panel);
            assert!(state.decisions[0].gate, "half of 125 ticks per step");
        }
        state.update(panel);
        assert!(!state.decisions[0].gate);
    }

    #[test]
    fn a_one_tick_external_gate_is_visible_on_its_onset() {
        let mut state = State::with_bank(Bank::blank());
        let panel = PanelState::new();
        state.bank.sequences[0].set_note(0, 60);
        state.bank.sequences[0].gate = 0.05;
        state.sequencer.playing = true;

        state.external_sync(1, 0, 10);
        state.update(panel);
        assert!(state.decisions[0].gate);
        assert_eq!(state.decisions[0].note, 60);
        assert_ne!(state.decisions[0].trigger, 0);
        state.update(panel);
        assert!(!state.decisions[0].gate);
    }

    #[test]
    fn fractional_internal_steps_hold_ties_until_the_next_step() {
        let mut state = State::with_bank(Bank::blank());
        let mut panel = PanelState::new();
        panel.knobs.set_normalized(KnobId::Bpm, 1.0); // 31.25 ticks per step
        state.bank.global.seq_division = 8;
        state.bank.sequences[0].set_note(0, 60);
        let mut tied = Step::note(61);
        tied.set_tie(true);
        for step in 1..=4 {
            state.bank.sequences[0].set(step, tied);
        }
        state.sequencer.playing = true;

        for _ in 0..200 {
            state.update(panel);
            if (1..=5).contains(&state.sequencer.counter) {
                assert!(
                    state.decisions[0].gate,
                    "the gate dropped between tied steps"
                );
                assert_eq!(state.decisions[0].note, 60);
                assert_eq!(state.decisions[0].trigger, 1);
            }
        }
        assert_eq!(state.sequencer.counter, 6);
        assert!(!state.decisions[0].gate, "the rest ends the tie");
    }

    #[test]
    fn repeated_notes_retrigger_but_ties_do_not() {
        let mut state = State::with_bank(Bank::blank());
        let panel = PanelState::new();
        state.bank.sequences[0].set_note(0, 60);
        state.bank.sequences[0].set_note(1, 60);
        let mut tied = Step::note(60);
        tied.set_tie(true);
        state.bank.sequences[0].set(2, tied);
        state.bank.sequences[0].gate = 1.0;
        state.sequencer.playing = true;

        state.external_sync(1, 0, 10);
        state.tick(panel, 0.0);
        let first = state.decisions[0].trigger;

        state.external_sync(1, 0, 10);
        state.tick(panel, 0.0);
        let repeated = state.decisions[0].trigger;
        assert!(repeated > first, "a repeated onset must retrigger");
        assert!(state.decisions[0].legato);

        state.external_sync(1, 0, 10);
        state.tick(panel, 0.0);
        assert_eq!(
            state.decisions[0].trigger, repeated,
            "a tie is not an onset"
        );
    }

    #[test]
    fn a_short_gate_holds_a_note_into_its_tie() {
        let mut state = State::with_bank(Bank::blank());
        let panel = PanelState::new();
        let ticks_per_step = 10;
        state.bank.sequences[0].set_note(0, 60);
        let mut tied = Step::note(60);
        tied.set_tie(true);
        state.bank.sequences[0].set(1, tied);
        // A short gate must still reach the tie without closing the envelope.
        state.bank.sequences[0].gate = 0.5;
        state.sequencer.playing = true;

        state.external_sync(1, 0, ticks_per_step);
        state.tick(panel, 0.001);
        let first = state.decisions[0];
        assert!(first.gate);
        assert_eq!(first.note, 60);

        // The next edge is a little late; the previous period is only an
        // estimate and must not cause a gap before the tie.
        for _ in 0..(ticks_per_step + 2) {
            state.tick(panel, 0.001);
            assert!(state.decisions[0].gate, "voice closed before the tie");
        }

        state.external_sync(1, 0, ticks_per_step);
        state.tick(panel, 0.001);
        assert!(state.decisions[0].gate);
        assert_eq!(state.decisions[0].note, 60);
        assert_eq!(
            state.decisions[0].trigger, first.trigger,
            "the tie retriggered"
        );
    }

    #[test]
    fn an_external_tie_releases_when_the_clock_times_out() {
        let mut state = State::with_bank(Bank::blank());
        let panel = PanelState::new();
        state.bank.sequences[0].set_note(0, 60);
        let mut tied = Step::note(61);
        tied.set_tie(true);
        state.bank.sequences[0].set(1, tied);
        state.sequencer.playing = true;

        state.external_sync(1, 0, 10);
        for _ in 1..EXTERNAL_TIMEOUT_TICKS {
            state.update(panel);
            assert!(state.decisions[0].gate);
        }
        state.update(panel);
        assert!(!state.decisions[0].gate);
        assert_eq!(state.sequencer.counter, 1);

        state.external_sync(1, 0, 10);
        state.update(panel);
        assert!(state.decisions[0].gate);
        assert_eq!(
            state.decisions[0].note, 61,
            "the expired note must not carry over"
        );
    }

    #[test]
    fn a_full_gate_wraps_into_a_tie_at_the_loop_end() {
        let mut state = State::with_bank(Bank::blank());
        let panel = PanelState::new();
        let ticks_per_step = 10;
        let mut tied = Step::note(55);
        tied.set_tie(true);
        let sequence = &mut state.bank.sequences[0];
        sequence.length = 2;
        sequence.set(0, tied);
        sequence.set_note(1, 55);
        sequence.gate = 0.5;
        state.sequencer.playing = true;

        // Reach the last step of the loop; its next step wraps to the tie at
        // index 0, so its gate must last the whole step.
        state.external_sync(1, 0, ticks_per_step);
        state.tick(panel, 0.0);
        state.external_sync(1, 0, ticks_per_step);
        state.tick(panel, 0.0);
        assert_eq!(state.sequencer.steps[0], 1);
        assert_eq!(state.decisions[0].note, 55);

        for _ in 0..(ticks_per_step / 2 + 1) {
            state.tick(panel, 0.001);
            assert!(
                state.sequencer.gates[0],
                "gate closed before the wrapped tie"
            );
        }
    }

    #[test]
    fn focus_and_step_toggle_program_one_key_and_clear_resets_it() {
        let mut state = State::with_bank(Bank::blank());
        let mut panel = PanelState::new();
        state.tick(panel, 0.001);

        panel.buttons.set_pressed(ButtonId::Key7, true);
        state.tick(panel, 0.001);
        panel.buttons.set_pressed(ButtonId::Key7, false);
        state.tick(panel, 0.001);
        assert_eq!(state.sequencer.focus, 7);

        panel.buttons.set_pressed(ButtonId::Seq1Step3, true);
        state.tick(panel, 0.001);
        panel.buttons.set_pressed(ButtonId::Seq1Step3, false);
        state.tick(panel, 0.001);
        assert_eq!(state.bank.sequences[0].get(2).note, key_midi(7));
        assert_eq!(state.sequencer.cursor, 2);

        // Pressing the same focused key on the same beat clears it.
        panel.buttons.set_pressed(ButtonId::Seq1Step3, true);
        state.tick(panel, 0.001);
        panel.buttons.set_pressed(ButtonId::Seq1Step3, false);
        state.tick(panel, 0.001);
        assert!(state.bank.sequences[0].get(2).is_rest());

        // Program two steps, then CLEAR wipes the whole sequence.
        state.bank.sequences[0].set_note(0, key_midi(7));
        state.bank.sequences[0].set_note(1, key_midi(9));
        press(&mut state, &mut panel, ButtonId::SeqClear);
        assert_eq!(state.bank.sequences[0].note_count(), 0);
    }

    #[test]
    fn physical_steps_outside_the_loop_cannot_overwrite_hidden_notes() {
        let mut bank = Bank::factory();
        bank.sequences[0].length = 2;
        let hidden = bank.sequences[0].get(2);
        let mut state = State::with_physical_bank(bank);
        let mut panel = PanelState::new();
        press(&mut state, &mut panel, ButtonId::Seq1Step3);
        assert_eq!(state.bank.sequences[0].get(2), hidden);
        assert_eq!(state.sequencer.cursor, 0);
    }

    #[test]
    fn clearing_a_tied_step_releases_it_without_stopping_transport() {
        let mut state = State::with_bank(Bank::blank());
        let mut panel = PanelState::new();
        let mut tie = Step::note(61);
        tie.set_tie(true);
        state.bank.sequences[0].set_note(0, 60);
        state.bank.sequences[0].set(1, tie);
        press(&mut state, &mut panel, ButtonId::Play);
        state.external_sync(1, 0, 800);
        state.update(panel);
        assert!(state.decisions[0].gate);
        assert!(state.sequencer_hold_gate[0]);

        press(&mut state, &mut panel, ButtonId::SeqClear);
        assert!(!state.decisions[0].gate);
        assert!(!state.sequencer_hold_gate[0]);
        assert_eq!(state.sequencer.notes[0], Step::REST);
        assert!(state.sequencer.playing);
        assert_eq!(state.sequencer.counter, 1);
    }

    #[test]
    fn load_on_an_internal_step_boundary_still_gives_a_gate_off_tick() {
        let mut state = State::with_bank(Bank::blank());
        let mut panel = PanelState::new();
        state.bank.sequences[0].set_note(0, 60);
        state.saved.sequences[0].set_note(1, 63);
        press(&mut state, &mut panel, ButtonId::Play);
        state.sequencer.phase = 0.999;
        state.update(panel);
        assert!(state.decisions[0].gate);
        assert_eq!(state.sequencer.counter, 1);

        state.sequencer.phase = 0.999;
        let expected_phase = state.sequencer.phase + 2.0 * state.clock_hz() / CONTROL_RATE - 1.0;
        panel.buttons.set_pressed(ButtonId::Load, true);
        state.update(panel);
        assert!(!state.decisions[0].gate);
        assert_eq!(state.sequencer.counter, 1);
        assert!(state.sequencer.phase >= 1.0);

        panel.buttons.set_pressed(ButtonId::Load, false);
        state.update(panel);
        assert!(state.decisions[0].gate);
        assert_eq!(state.decisions[0].note, 63);
        assert_eq!(state.sequencer.counter, 2);
        assert!((state.sequencer.phase - expected_phase).abs() < 1e-6);
    }

    #[test]
    fn recalled_tie_does_not_inherit_pitch_from_the_previous_pattern() {
        let mut state = State::with_bank(Bank::blank());
        let mut panel = PanelState::new();
        let mut tie = Step::note(63);
        tie.set_tie(true);
        state.saved.sequences[0].set(1, tie);
        state.bank.sequences[0].set_note(0, 60);
        state.bank.sequences[0].set(1, tie);
        press(&mut state, &mut panel, ButtonId::Play);
        state.external_sync(1, 0, 800);
        state.update(panel);
        assert_eq!(state.decisions[0].note, 60);

        panel.buttons.set_pressed(ButtonId::Key0, true);
        press(&mut state, &mut panel, ButtonId::Load);
        assert_eq!(
            state.decisions[0].note,
            key_midi(0),
            "live keys are unaffected"
        );
        assert!(state.decisions[0].gate);
        assert!(!state.sequencer.gates[0]);

        panel.buttons.set_pressed(ButtonId::Key0, false);
        state.external_sync(1, 0, 800);
        state.update(panel);
        assert_eq!(state.decisions[0].note, 63);
        assert!(state.decisions[0].gate);
    }

    #[test]
    fn the_arp_cycles_up_down_and_updown() {
        assert_eq!(arp_note(&[60, 64, 67], 0, 0, 1), 60);
        assert_eq!(arp_note(&[60, 64, 67], 1, 0, 1), 64);
        assert_eq!(arp_note(&[60, 64, 67], 3, 0, 1), 60);
        assert_eq!(arp_note(&[60, 64, 67], 0, 1, 1), 67);
        assert_eq!(arp_note(&[60, 64, 67], 1, 1, 1), 64);
        assert_eq!(arp_note(&[60, 64, 67], 0, 2, 1), 60);
        assert_eq!(arp_note(&[60, 64, 67], 2, 2, 1), 67);
        assert_eq!(arp_note(&[60, 64, 67], 3, 2, 1), 64);
        assert_eq!(arp_note(&[60, 64, 67], 0, 0, 2), 60);
        assert_eq!(arp_note(&[60, 64, 67], 3, 0, 2), 72);
        assert_ne!(arp_note(&[60, 64, 67], 5, 3, 2), Step::REST);
    }

    #[test]
    fn arp_starts_immediately_at_the_bottom_and_restarts_after_release() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = panel_with_keys(&[7, 0, 4]);
        panel.switches.set_on(SwitchId::ArpEnabled, true);
        state.bank.global.arp_mode = 0; // UP
        state.bank.global.arp_octaves = 1;
        let mut idle = panel;
        idle.buttons = ButtonState::EMPTY;
        state.update(idle);

        state.update(panel);
        assert_eq!(
            state.keys.note(),
            Some(7),
            "direct voice would pick the top key"
        );
        assert_eq!(state.arp.step, 1);
        assert_eq!(state.decisions[0].note, key_midi(0));
        assert!(state.decisions[0].gate);
        for _ in 0..400 {
            state.update(panel);
        }
        assert!(state.arp.step > 1);

        state.update(idle);
        assert!(!state.decisions[0].gate);
        state.update(panel);
        assert_eq!(state.arp.step, 1);
        assert_eq!(state.decisions[0].note, key_midi(0));
        assert!(state.decisions[0].gate);
    }

    #[test]
    fn the_arp_gates_the_live_instrument() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = panel_with_keys(&[0, 4, 7]);
        panel.switches.set_on(SwitchId::ArpEnabled, true);
        state.bank.global.bpm = 240.0;
        panel.knobs.set_normalized(KnobId::Bpm, 1.0);
        state.bank.global.seq_division = 8;
        for _ in 0..40 {
            state.tick(panel, 0.001);
        }
        assert!(state.arp.note != Step::REST);
        assert!(state.decisions[0].gate);
    }

    #[test]
    fn transpose_and_octave_shift_the_live_note() {
        let mut state = State::with_bank(Bank::factory());
        let mut panel = panel_with_keys(&[12]);
        state.tick(panel, 0.001);
        let base = key_midi(12);

        press(&mut state, &mut panel, ButtonId::Transpose);
        state.tick(panel, 0.001);
        assert_eq!(state.transpose, 1);
        press(&mut state, &mut panel, ButtonId::Transpose);
        state.tick(panel, 0.001);
        assert_eq!(state.transpose, -1);

        panel.buttons.set_pressed(ButtonId::OctaveUp, true);
        state.tick(panel, 0.001);
        assert_eq!(state.octave, 1);
        panel.buttons.set_pressed(ButtonId::OctaveUp, false);
        state.tick(panel, 0.001);
        assert_eq!(state.octave, 0);
        panel.buttons.set_pressed(ButtonId::OctaveDown, true);
        state.tick(panel, 0.001);
        assert_eq!(state.octave, -1);
        panel.buttons.set_pressed(ButtonId::OctaveDown, false);
        state.tick(panel, 0.001);
        assert_eq!(state.octave, 0);

        assert_eq!(state.decisions[0].note, base);
    }

    fn hold_long(state: &mut State, panel: &mut PanelState, button: ButtonId) {
        panel.buttons.set_pressed(button, true);
        for _ in 0..(LONG_PRESS_TICKS + 50) {
            state.update(*panel);
        }
        panel.buttons.set_pressed(button, false);
        state.update(*panel);
    }

    #[test]
    fn physical_taps_act_only_on_release() {
        let mut state = State::with_physical_bank(Bank::factory());
        let mut panel = PanelState::new();
        for (button, switch) in [
            (ButtonId::Arp, SwitchId::ArpEnabled),
            (ButtonId::Hold, SwitchId::Hold),
        ] {
            panel.buttons.set_pressed(button, true);
            for _ in 0..LONG_PRESS_TICKS - 1 {
                state.update(panel);
            }
            assert!(!state.panel.switches.is_on(switch));
            panel.buttons.set_pressed(button, false);
            state.update(panel);
            assert!(state.panel.switches.is_on(switch));
        }
        assert_eq!(state.bank.global.arp_mode, 0);
        assert_eq!(state.bank.global.arp_octaves, 1);
        press(&mut state, &mut panel, ButtonId::Transpose);
        assert_eq!(state.transpose, 1);
        assert_eq!(state.key_transpose, 0);
    }

    #[test]
    fn physical_long_presses_dont_fire_taps_or_lose_the_latched_chord() {
        let mut state = State::with_physical_bank(Bank::factory());
        let mut panel = PanelState::new();
        press(&mut state, &mut panel, ButtonId::Arp);
        press(&mut state, &mut panel, ButtonId::Hold);
        press(&mut state, &mut panel, ButtonId::Key0);
        assert_eq!(state.keys.count(), 1);

        hold_long(&mut state, &mut panel, ButtonId::Arp);
        assert!(state.panel.switches.is_on(SwitchId::ArpEnabled));
        assert_eq!(state.bank.global.arp_mode, 1);
        assert_eq!(state.panel_notice(), Some(PanelNotice::ArpMode(1)));

        hold_long(&mut state, &mut panel, ButtonId::Hold);
        assert!(state.panel.switches.is_on(SwitchId::Hold));
        assert_eq!(state.keys.count(), 1);
        assert_eq!(state.bank.global.arp_octaves, 2);
        assert_eq!(state.panel_notice(), Some(PanelNotice::ArpOctaves(2)));

        hold_long(&mut state, &mut panel, ButtonId::Transpose);
        assert_eq!(state.transpose, 0);
        assert_eq!(state.key_transpose, 1);
        assert_eq!(state.panel_notice(), Some(PanelNotice::KeyTranspose(1)));
        for _ in 0..NOTICE_TICKS {
            state.update(panel);
        }
        assert_eq!(state.panel_notice(), None);
    }

    #[test]
    fn when_not_playing_each_track_keeps_its_own_note() {
        let mut state = State::with_bank(Bank::factory());
        let panel = PanelState::new();
        state.tick(panel, 0.001);
        for note in state.sequencer.notes.iter().take(MAX_VOICES) {
            assert_eq!(*note, Step::REST);
        }
    }
}
