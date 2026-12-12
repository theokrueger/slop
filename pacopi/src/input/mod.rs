//! Instantaneous input state, and the generic [`Input`] front-end.
//!
//! The only seam between the machine and the outside world is the
//! [`PacopiInput`] trait: `rp2350_input::Rp2350Input` reads the real panel,
//! `sim_input::SimInput` is fed by the host simulator. Everything downstream
//! ([`crate::state`], [`crate::output`]) is target-agnostic.
//!
//! Scope: this module reports *instantaneous* state only — a snapshot of which
//! buttons are down, where each switch sits, where each knob points and which
//! option each discrete selector is in. Debouncing, edge detection, toggle-change
//! tracking, chord recognition and latching all belong to [`crate::state`].
//!
//! Controls are reported as snapshots, not as per-control trait objects:
//! [`ButtonState`], [`SwitchState`] and [`KnobState`] hold the whole panel, and
//! [`PacopiInput`] is the only backend seam. This keeps the hot path to one
//! virtual call per control tick instead of one per physical control.
//!
//! Selector-style controls (PWM mode, sub wave, …) are **detented knob values**
//! rather than a fourth discrete kind, because every patch value must be
//! storable as an `f32`; see [`crate::params`]. On the board they are real
//! three-position switches; the VCO range is the one continuous selector pot.
//!
//! The *inventory* of controls lives in [`panel`]: [`ButtonId`], [`SwitchId`]
//! and [`KnobId`], grouped into [`ControlGroup`] sections, so the simulator and
//! the board can never disagree about which controls exist or how they are
//! grouped.

pub mod panel;
pub mod switch;
#[cfg(any(feature = "rp2350", test))]
#[doc(hidden)]
pub mod sync;

#[cfg(feature = "rp2350")]
pub mod rp2350_input;
#[cfg(feature = "sim")]
pub mod sim_input;

pub use panel::{
    BEND_X, BEND_Y, ButtonId, ButtonState, ControlGroup, KEY_BASE_MIDI, KEY_COUNT, KEY_NAMES,
    KnobId, KnobReading, KnobState, PanelState, SEQUENCER_MEASURES, SEQUENCER_STEPS, STEP_BUTTONS,
    SwitchId, SwitchState, key_is_black, key_midi, key_name,
};
pub use switch::SwitchPosition;

/// Source of instantaneous panel state: one implementation per target.
pub trait PacopiInput {
    /// Sample the whole panel.
    ///
    /// Called once per control tick, so it must not block or sleep: a slow scan
    /// here stalls the whole control loop.
    fn poll(&mut self) -> PanelState;
}

/// Generic input front-end: owns a backend and caches the latest snapshot.
///
/// Target-agnostic code takes an `Input<impl PacopiInput>` (or
/// [`PlatformInput`]) and never sees which backend is behind it.
pub struct Input<I: PacopiInput> {
    backend: I,
    panel: PanelState,
}

impl<I: PacopiInput> Input<I> {
    pub fn new(backend: I) -> Self {
        Self {
            backend,
            panel: PanelState::new(),
        }
    }

    /// The backend, for target-specific setup (pin maps, simulator scripts).
    pub fn backend(&self) -> &I {
        &self.backend
    }

    /// Mutable backend access, for injecting input in the simulator.
    pub fn backend_mut(&mut self) -> &mut I {
        &mut self.backend
    }

    /// Most recent snapshot, without polling again.
    pub fn panel(&self) -> PanelState {
        self.panel
    }

    /// Most recent button snapshot, without polling again.
    pub fn buttons(&self) -> ButtonState {
        self.panel.buttons
    }

    /// Most recent switch snapshot, without polling again.
    pub fn switches(&self) -> SwitchState {
        self.panel.switches
    }

    /// Most recent knob snapshot, without polling again.
    pub fn knobs(&self) -> KnobState {
        self.panel.knobs
    }

    /// Poll the backend and cache the result.
    pub fn update(&mut self) -> PanelState {
        self.panel = self.backend.poll();
        self.panel
    }
}

/// The backend this build targets.
#[cfg(feature = "sim")]
pub type PlatformInput = sim_input::SimInput;

/// The backend this build targets.
#[cfg(feature = "rp2350")]
pub type PlatformInput = rp2350_input::Rp2350Input;

#[cfg(test)]
mod tests {
    // The crate is `no_std`; only the host test harness needs `std`.
    extern crate std;

    use super::*;

    /// A backend that reports whatever panel it was handed, so `Input` can be
    /// tested without either platform backend.
    struct TestInput {
        panel: PanelState,
        polls: usize,
    }

    impl TestInput {
        fn new() -> Self {
            Self {
                panel: PanelState::new(),
                polls: 0,
            }
        }
    }

    impl PacopiInput for TestInput {
        fn poll(&mut self) -> PanelState {
            self.polls += 1;
            self.panel
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn knob_reading_normalizes_and_clamps() {
        let reading = KnobReading::new(0.0, 4095.0);
        assert!(close(reading.normalized(), 0.0));

        let mut panel = PanelState::new();
        panel.knobs.set_normalized(KnobId::Cutoff, 0.5);
        assert!(close(panel.knobs.reading(KnobId::Cutoff).normalized(), 0.5));

        let clamped = KnobReading {
            min: 100.0,
            max: 200.0,
            value: 255.0,
        };
        assert!(close(clamped.normalized(), 1.0));
        let degenerate = KnobReading::new(7.0, 7.0);
        assert!(close(degenerate.normalized(), 0.0));
    }

    #[test]
    fn switch_position_round_trips_and_toggles() {
        assert!(SwitchPosition::from_bool(true).is_on());
        assert!(!SwitchPosition::from_bool(false).is_on());
        assert_eq!(SwitchPosition::On.toggled(), SwitchPosition::Off);
        assert_eq!(SwitchPosition::Off.toggled(), SwitchPosition::On);
    }

    #[test]
    fn input_caches_the_last_poll_and_exposes_each_kind() {
        let mut input = Input::new(TestInput::new());

        // Before any poll: the resting panel, not the backend's contents.
        assert_eq!(input.panel(), PanelState::new());
        assert_eq!(input.backend().polls, 0);

        input
            .backend_mut()
            .panel
            .buttons
            .set_pressed(ButtonId::Key2, true);
        input
            .backend_mut()
            .panel
            .switches
            .set_on(SwitchId::ArpEnabled, true);
        input
            .backend_mut()
            .panel
            .knobs
            .set_normalized(KnobId::Attack, 0.4);
        let panel = input.update();
        assert_eq!(input.backend().polls, 1);
        assert!(panel.buttons.is_pressed(ButtonId::Key2));
        assert!(input.buttons().is_pressed(ButtonId::Key2));
        assert!(input.switches().is_on(SwitchId::ArpEnabled));
        assert!(close(input.knobs().normalized(KnobId::Attack), 0.4));

        // `panel()` is the cached copy and does not poll again.
        assert_eq!(input.panel(), panel);
        assert_eq!(input.backend().polls, 1);
    }
}
