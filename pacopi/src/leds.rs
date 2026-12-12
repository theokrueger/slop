//! Panel LEDs through two TLC59116 I²C constant-current drivers.
//!
//! Chip 0 (0x60) drives the 16 step LEDs; chip 1 (0x61) drives the four
//! status LEDs on OUT10..OUT13. The anodes go to +5 V and the cathodes to
//! the drivers; R5/R6 (3.3 kΩ) set the channel current to ~5.7 mA.
//! Channel meanings live in [`crate::lamps`]; this module packs writes and
//! keeps track of what each chip has acknowledged.

use crate::lamps::{self, Bank, Indicators};
use crate::output::OutputState;
use crate::panel_i2c::{Delay, PanelClient, PanelWrite};
use crate::state::State;

pub(crate) const ADDR_STEPS: u8 = 0x60;
pub(crate) const ADDR_STATUS: u8 = 0x61;

// TLC59116 tables 3–5 and 14. MODE1.OSC=0 turns the oscillator on and
// disables All Call and subaddresses. MODE2.OCH=0 updates outputs on STOP,
// and DMBLNK=0 selects group dimming (unused in individual PWM mode).
const AUTO_INCREMENT: u8 = 0x80; // AI[2:0]=100, all registers
const MODE_WRITE: [u8; 3] = [AUTO_INCREMENT, 0x00, 0x00]; // MODE1, MODE2
const LEDOUT_WRITE: [u8; 5] = [AUTO_INCREMENT | 0x14, 0xAA, 0xAA, 0xAA, 0xAA];
const IREF_WRITE: [u8; 2] = [0x1C, 0xFF]; // power-on gain; 0x1D is EFLAG1
const PWM_CONTROL: u8 = AUTO_INCREMENT | 0x02; // PWM0 through PWM15
const OSC_STARTUP_US: u32 = 500;
const RETRY_US: u32 = 50_000;

#[derive(Clone, Copy)]
enum LedPhase {
    Mode,
    Outputs,
    Gain,
    Pwm,
}

pub(crate) struct LedBank {
    desired: Bank,
    acknowledged: Option<Bank>,
    phase: LedPhase,
    delay: Delay,
}

impl LedBank {
    const fn new() -> Self {
        Self {
            desired: [0; 16],
            acknowledged: None,
            phase: LedPhase::Mode,
            delay: Delay::new(),
        }
    }

    pub(crate) fn next_write(&mut self, now: u32, client: PanelClient) -> Option<PanelWrite> {
        if !self.delay.ready(now) {
            return None;
        }
        match self.phase {
            LedPhase::Mode => Some(PanelWrite::new(client, &MODE_WRITE, &[])),
            LedPhase::Outputs => Some(PanelWrite::new(client, &LEDOUT_WRITE, &[])),
            LedPhase::Gain => Some(PanelWrite::new(client, &IREF_WRITE, &[])),
            LedPhase::Pwm if self.acknowledged != Some(self.desired) => {
                Some(PanelWrite::new(client, &[PWM_CONTROL], &self.desired))
            }
            LedPhase::Pwm => None,
        }
    }

    pub(crate) fn complete(&mut self, now: u32, write: &PanelWrite, ok: bool) {
        if !ok {
            // The bank may have lost power or accepted only part of the write.
            self.acknowledged = None;
            self.phase = LedPhase::Mode;
            self.delay.wait(now, RETRY_US);
            return;
        }

        self.phase = match self.phase {
            LedPhase::Mode => {
                self.delay.wait(now, OSC_STARTUP_US);
                LedPhase::Outputs
            }
            LedPhase::Outputs => LedPhase::Gain,
            LedPhase::Gain => LedPhase::Pwm,
            LedPhase::Pwm => {
                // The desired bank can change while the FIFO is on the wire.
                let mut acknowledged = [0; 16];
                acknowledged.copy_from_slice(&write.bytes()[1..]);
                self.acknowledged = Some(acknowledged);
                LedPhase::Pwm
            }
        };
    }
}

pub(crate) struct LedDriver {
    pub(crate) steps: LedBank,
    pub(crate) status: LedBank,
}

impl LedDriver {
    pub(crate) const fn new() -> Self {
        Self {
            steps: LedBank::new(),
            status: LedBank::new(),
        }
    }

    pub(crate) fn sample(&mut self, state: &State, out: &OutputState) {
        let sequence = &state.bank.sequences[state.selected];
        self.steps.desired = lamps::steps(
            sequence,
            crate::input::key_midi(out.seq_focus),
            out.step[0] as usize,
            out.playing,
        );
        self.status.desired = lamps::status(&Indicators {
            playing: out.playing,
            arp: out.arp,
            hold: out.hold,
            transpose: state.transpose,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_led_init_pwm_packing_and_retry() {
        let mut bank = LedBank::new();
        let client = PanelClient::Status;
        let mode = bank.next_write(0, client).unwrap();
        assert_eq!(mode.bytes(), &[0x80, 0, 0]);
        bank.complete(0, &mode, true);
        assert!(bank.next_write(499, client).is_none());
        let outputs = bank.next_write(500, client).unwrap();
        assert_eq!(outputs.bytes(), &[0x94, 0xAA, 0xAA, 0xAA, 0xAA]);
        bank.complete(500, &outputs, true);
        let gain = bank.next_write(501, client).unwrap();
        assert_eq!(gain.bytes(), &[0x1C, 0xFF]);
        bank.complete(501, &gain, true);

        bank.desired = core::array::from_fn(|i| i as u8);
        let pwm = bank.next_write(502, client).unwrap();
        assert_eq!(pwm.bytes()[0], 0x82);
        assert_eq!(&pwm.bytes()[1..], &bank.desired);
        bank.desired[15] = 0xFF;
        bank.complete(503, &pwm, true);
        let latest = bank.next_write(503, client).unwrap();
        assert_eq!(latest.bytes()[16], 0xFF);
        bank.complete(504, &latest, true);
        assert!(bank.next_write(504, client).is_none());

        bank.desired[0] = 0xFF;
        let pwm = bank.next_write(505, client).unwrap();
        bank.complete(506, &pwm, false);
        assert!(bank.next_write(506 + RETRY_US - 1, client).is_none());
        assert_eq!(
            bank.next_write(506 + RETRY_US, client).unwrap().bytes(),
            &MODE_WRITE,
        );
    }
}
