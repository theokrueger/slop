//! Host-side [`PacopiInput`] backend.
//!
//! The simulator feeds this directly: the browser UI, scripted events, or
//! recorded traces. It holds a complete [`PanelState`] and exposes setters for
//! every kind, so the simulator can drive any control by id without knowing
//! which section it belongs to.
//!
//! Two details make the virtual panel behave like the real one:
//!
//! * Momentary performance buttons (ARP and HOLD) are latched into the
//!   corresponding [`SwitchId`] on the rising edge. The browser exposes their
//!   long-press settings separately in the performance dock.
//! * [`SimInput::sync_patch`] moves every virtual pot to a recalled patch, which
//!   is what the real panel cannot do — hence the soft-takeover logic in
//!   [`crate::state`].

use super::{ButtonId, KnobId, KnobState, PacopiInput, PanelState, SwitchId, SwitchPosition};
use crate::params::{ParamId, Patch};

/// Simulated panel: state is set programmatically, then polled.
#[derive(Clone, Copy, Debug)]
pub struct SimInput {
    panel: PanelState,
}

impl SimInput {
    /// Every control at rest: nothing pressed, switches off, knobs at zero.
    pub fn new() -> Self {
        let mut input = Self {
            panel: PanelState::new(),
        };
        // Centre the bender.
        input.set_knob(KnobId::BendX, 0.5);
        input.set_knob(KnobId::BendY, 0.5);
        input.set_knob(KnobId::Master, 0.8);
        input.set_knob(KnobId::Bpm, 0.4);
        input
    }

    /// Start with every pot at a patch's stored position.
    pub fn with_patch(patch: &Patch) -> Self {
        let mut input = Self::new();
        input.sync_patch(patch);
        input
    }

    pub fn panel(&self) -> PanelState {
        self.panel
    }

    /// Drive one panel button (`true` = held down).
    ///
    /// Virtual performance buttons latch only on a press edge.
    pub fn set_button(&mut self, button: ButtonId, pressed: bool) {
        let was = self.panel.buttons.is_pressed(button);
        self.panel.buttons.set_pressed(button, pressed);
        if pressed
            && !was
            && let Some(switch) = latch_target(button)
        {
            self.panel.switches.toggle(switch);
        }
    }

    pub fn press(&mut self, button: ButtonId) {
        self.set_button(button, true);
    }

    pub fn release(&mut self, button: ButtonId) {
        self.set_button(button, false);
    }

    /// Drive one key. Returns whether `button` is actually a key.
    pub fn set_key(&mut self, button: ButtonId, down: bool) -> bool {
        if !button.is_key() {
            return false;
        }
        self.set_button(button, down);
        true
    }

    pub fn release_all_buttons(&mut self) {
        self.panel.release_buttons();
    }

    pub fn set_switch(&mut self, switch: SwitchId, position: SwitchPosition) {
        self.panel.switches.set_position(switch, position);
    }

    pub fn flip_switch(&mut self, switch: SwitchId) {
        self.panel.switches.toggle(switch);
    }

    /// Drive one knob from a UI control in `0.0..=1.0`.
    pub fn set_knob(&mut self, knob: KnobId, normalized: f32) {
        self.panel.knobs.set_normalized(knob, normalized);
    }

    /// Drive one knob's raw value, in that knob's own units.
    pub fn set_knob_value(&mut self, knob: KnobId, value: f32) {
        self.panel.knobs.set_value(knob, value);
    }

    /// Recalibrate one knob (raw units at each end stop).
    pub fn calibrate_knob(&mut self, knob: KnobId, min: f32, max: f32) {
        self.panel.knobs.set_range(knob, min, max);
    }

    /// Move all thirty patch controls to a recalled patch. The bender stays centred.
    pub fn sync_patch(&mut self, patch: &Patch) {
        for param in ParamId::ALL {
            self.set_knob(KnobId::from_param(param), patch.get(param));
        }
    }

    /// Copy knob positions into a snapshot (used by `/state`).
    pub fn knobs(&self) -> KnobState {
        self.panel.knobs
    }
}

impl Default for SimInput {
    fn default() -> Self {
        Self::new()
    }
}

/// The switch a momentary performance button latches.
fn latch_target(button: ButtonId) -> Option<SwitchId> {
    match button {
        ButtonId::Arp => Some(SwitchId::ArpEnabled),
        ButtonId::Hold => Some(SwitchId::Hold),
        _ => None,
    }
}

impl PacopiInput for SimInput {
    fn poll(&mut self) -> PanelState {
        self.panel
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::input::ControlGroup;
    use crate::params::Patch;

    #[test]
    fn sim_input_starts_at_rest_with_a_centred_bender() {
        let mut input = SimInput::new();
        let panel = input.poll();
        assert_eq!(panel.buttons.bits(), 0);
        assert_eq!(panel.switches.bits(), 0);
        assert!((panel.knobs.normalized(KnobId::BendX) - 0.5).abs() < 1e-6);
        assert!((panel.knobs.normalized(KnobId::BendY) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn every_control_kind_is_independently_drivable() {
        let mut input = SimInput::new();
        input.press(ButtonId::Key3);
        input.press(ButtonId::Save);
        input.set_switch(SwitchId::ArpEnabled, SwitchPosition::On);
        input.set_knob(KnobId::Sustain, 0.25);
        input.set_knob(KnobId::Cutoff, 0.75);

        let panel = input.poll();
        assert!(panel.buttons.is_pressed(ButtonId::Key3));
        assert!(panel.buttons.is_pressed(ButtonId::Save));
        assert_eq!(panel.buttons.pressed_in(ControlGroup::Keys).count(), 1);
        assert!(panel.switches.is_on(SwitchId::ArpEnabled));
        assert!((panel.knobs.normalized(KnobId::Sustain) - 0.25).abs() < 1e-6);
        assert!((panel.knobs.normalized(KnobId::Cutoff) - 0.75).abs() < 1e-6);
    }

    #[test]
    fn performance_buttons_latch_switches_once() {
        let mut input = SimInput::new();
        input.press(ButtonId::Arp);
        assert!(input.panel().switches.is_on(SwitchId::ArpEnabled));
        input.release(ButtonId::Arp);
        assert!(input.panel().switches.is_on(SwitchId::ArpEnabled));

        // A second press toggles it back off.
        input.press(ButtonId::Arp);
        assert!(!input.panel().switches.is_on(SwitchId::ArpEnabled));
    }

    #[test]
    fn keys_are_a_subset_of_buttons() {
        let mut input = SimInput::new();
        assert!(input.set_key(ButtonId::Key7, true));
        assert!(!input.set_key(ButtonId::Save, true), "Save is not a key");
        assert!(input.panel().buttons.is_pressed(ButtonId::Key7));
        assert!(!input.panel().buttons.is_pressed(ButtonId::Save));
        input.release_all_buttons();
        assert_eq!(input.panel().buttons.bits(), 0);
    }

    #[test]
    fn knobs_keep_their_calibration_when_driven() {
        let mut input = SimInput::new();
        input.calibrate_knob(KnobId::Cutoff, 0.0, 4095.0);
        input.set_knob(KnobId::Cutoff, 0.5);
        let reading = input.panel().knobs.reading(KnobId::Cutoff);
        assert!((reading.value - 2047.5).abs() < 1e-3);
        assert!((reading.normalized() - 0.5).abs() < 1e-6);
        input.set_knob_value(KnobId::Cutoff, 4095.0);
        assert!((input.panel().knobs.normalized(KnobId::Cutoff) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn syncing_a_patch_moves_all_patch_pots_but_not_the_bender() {
        let patch = Patch::default();
        let mut input = SimInput::new();
        input.sync_patch(&patch);
        for param in ParamId::ALL {
            let knob = KnobId::from_param(param);
            assert!(
                (input.panel().knobs.normalized(knob) - patch.get(param)).abs() < 1e-6,
                "{param:?}"
            );
        }
        assert!((input.panel().knobs.normalized(KnobId::BendX) - 0.5).abs() < 1e-6);
    }
}
