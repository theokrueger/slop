//! Panel LEDs through two TLC59116 I²C constant-current drivers.
//!
//! Chip 0 (address 0x60) drives the 16 step LEDs; chip 1 (0x61) drives the
//! four populated status LEDs (`PLAY`..`TRANSPOSE`) on OUT10..OUT13. The TLC59116's outputs sink current, so each LED's anode goes
//! to +5 V and its cathode to the driver; the one resistor on each IREF pin
//! (R5, R6 = 3.3 kΩ) sets every channel's current to ~5.7 mA, and brightness
//! is the PWM register, not the resistor.
//!
//! What each channel means lives in [`crate::lamps`], which is pure and
//! host-tested; this module only owns the bus.
//!
//! Updates are deliberately at 60 Hz, not 1 kHz: the I²C bus is the slowest
//! thing on the board, and the eye cannot see the difference. Auto-increment
//! lets one 17-byte write update all 16 PWM registers; the four status lamps
//! use OUT10..OUT13 and the other outputs are simply left at zero.

use rp235x_hal as hal;

use hal::gpio::bank0::{Gpio16, Gpio17};
use hal::gpio::{FunctionI2c, Pin, PullUp};
use hal::i2c::I2C;
use hal::pac::I2C0;

use embedded_hal::i2c::I2c;

use crate::lamps::{self, Bank, Indicators};
use crate::output::OutputState;
use crate::state::State;

/// The concrete I²C handle, with the GPIO16/17 pinout.
pub type LedI2c = I2C<
    I2C0,
    (
        Pin<Gpio16, FunctionI2c, PullUp>,
        Pin<Gpio17, FunctionI2c, PullUp>,
    ),
>;

const ADDR_STEPS: u8 = 0x60;
const ADDR_STATUS: u8 = 0x61;

const MODE1: u8 = 0x00;
const MODE2: u8 = 0x01;
const PWM0: u8 = 0x02;
const LEDOUT0: u8 = 0x14;
/// Auto-increment flag (AI2) in the I²C control byte, with AI1 = AI0 = 0:
/// every register after the pointer is written in turn. MODE1's AI bits are
/// read-only, so this flag must be sent with each bulk PWM write.
const AUTO_INCREMENT: u8 = 0x80;
/// Output gain control. `0xFF` is the power-on default (CM = 1, HC = 1,
/// CC = 63 → VG = 127/128), which is the ×15 gain the 3.3 kΩ Rext and the
/// 5.7 mA channel current assume, so writing it changes nothing but states the
/// intent. `0x1D` is EFLAG1, read-only — writing there does nothing at all.
const IREF: u8 = 0x1C;

/// The two TLC59116s.
pub struct LedDriver {
    i2c: LedI2c,
    steps: Bank,
    status: Bank,
    initialised: bool,
}

impl LedDriver {
    pub fn new(i2c: LedI2c) -> Self {
        let mut driver = Self {
            i2c,
            steps: [0; 16],
            status: [0; 16],
            initialised: false,
        };
        driver.init();
        driver
    }

    /// Borrow the shared I²C0 bus for another device on the same bus.
    pub fn i2c(&mut self) -> &mut LedI2c {
        &mut self.i2c
    }

    fn write_reg(&mut self, address: u8, register: u8, value: u8) -> bool {
        self.i2c.write(address, &[register, value]).is_ok()
    }

    fn init(&mut self) {
        let mut ok = true;
        for address in [ADDR_STEPS, ADDR_STATUS] {
            // Normal operation, oscillator on. Auto-increment is not set here;
            // it is sent in each bulk write's control byte.
            ok &= self.write_reg(address, MODE1, 0x00);
            // Open-drain outputs, no blinking.
            ok &= self.write_reg(address, MODE2, 0x00);
            // All channels in individual PWM mode.
            for offset in 0..4u8 {
                ok &= self.write_reg(address, LEDOUT0 + offset, 0xAA);
            }
            // Full current gain; the actual current is set by Rext.
            ok &= self.write_reg(address, IREF, 0xFF);
            let mut blank = [0u8; 17];
            blank[0] = PWM0 | AUTO_INCREMENT;
            ok &= self.i2c.write(address, &blank).is_ok();
        }
        self.initialised = ok;
    }

    /// Push both PWM banks. Called at 60 Hz from the control loop.
    pub fn update(&mut self, state: &State, out: &OutputState) {
        if !self.initialised {
            // A transient NACK must not leave LEDOUT disabled permanently.
            self.init();
        }
        // The step row shows the focused key's steps and where the sequencer
        // is; the status row shows presses, latched performance state, and the
        // transpose switch. Both maps are pure functions in
        // `crate::lamps`, so they are covered by the host tests.
        let sequence = state.bank.sequences[state.selected];
        self.steps = lamps::steps(
            &sequence,
            crate::input::key_midi(out.seq_focus),
            out.step[0] as usize,
            out.playing,
        );

        self.status = lamps::status(&Indicators {
            playing: out.playing,
            arp: out.arp,
            hold: out.hold,
            transpose: state.transpose,
        });

        self.flush();
    }

    fn flush(&mut self) {
        for (address, bank) in [(ADDR_STEPS, &self.steps), (ADDR_STATUS, &self.status)] {
            let mut frame = [0u8; 17];
            frame[0] = PWM0 | AUTO_INCREMENT;
            frame[1..].copy_from_slice(bank);
            let _ = self.i2c.write(address, &frame);
        }
    }
}
