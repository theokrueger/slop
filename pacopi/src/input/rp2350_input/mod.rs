//! Board-side [`PacopiInput`] backend: the real panel.
//!
//! # Wiring
//!
//! * **Key/button matrix** — 8 columns on GP3..GP10 (pull-ups) and a 74HC138
//!   3-to-8 row decoder on GP0..GP2. Every switch has a 1N4148 in series, so
//!   any number of simultaneous presses is unambiguous.
//! * **Panel controls** — 24 patch pots and six mode selectors plus the two
//!   bender axes on two CD74HC4067 16:1 muxes, and master volume plus BPM on a
//!   third (bank C). A selector common sits at GND, the shared 1.65 V rail, or
//!   +3V3, so its mux reading snaps to one of the three detents. Select lines
//!   are GP11..GP14; GP15 enables bank A and a 74LVC1G04 inverts it for bank B.
//!   Bank C's enable is tied low. ADC0 (GP26) reads bank A, ADC1 (GP27) bank B
//!   and ADC2 (GP28) bank C. The 26 slide pots (24 patch pots plus master and
//!   BPM) have pad 1, the player/bottom end, at GND and pad 3, the far/top end,
//!   at +3V3, so a slider reads low at the bottom and high at the top. The six
//!   mode selectors use the same orientation: GND at the bottom, +3V3 at the
//!   top.
//! * **Bender** — J3 is a bare PS2-style thumbstick soldered flat on the board,
//!   not a breakout in a socket. Its H wiper is `POT_BENDX` (bank B channel 14,
//!   X = pitch) and its V wiper is `POT_BENDY` (channel 15, Y = filter); the H+
//!   pad is on the joystick's -x side and V+ on its -y side. The push switch
//!   is bank C channel 2 with a 100 k pull-up, so the bender LFO is active low.
//! * **LEDs** — two TLC59116s on I2C0 (GP16/GP17), see `leds.rs`; only the
//!   16 step lamps and 4 status lamps are populated.
//! * **DAC** — MCP4921 on SPI0 (GP18 SCK, GP19 MOSI, CS on GP20), see
//!   `output/rp2350_output.rs`.
//! * **Sync** — the top-left 3.5 mm jack is buffered to GP21 (clock) and GP22
//!   (reset). One clock edge is one step; a reset edge returns to step 0.
//!
//! This backend debounces buttons but does not map notes: it reports one [`PanelState`] per poll
//! and latches the performance switches from their buttons, exactly like
//! the simulator's `SimInput`. All musical logic lives in [`crate::state`].

use fugit::HertzU32;
use rp235x_hal as hal;

use hal::adc::{Adc, AdcPin};
use hal::gpio::bank0::{Gpio26, Gpio27, Gpio28};
use hal::gpio::{FunctionSio, Pin, PullNone, SioInput};
use hal::pac;

use super::{
    ButtonId, KnobId, KnobReading, KnobState, PacopiInput, PanelState, SwitchId, SwitchState,
};
use crate::params::PARAM_COUNT;

/// ADC pin on GP26 (mux bank A).
pub type AdcAPin = AdcPin<Pin<Gpio26, FunctionSio<SioInput>, PullNone>>;

/// ADC pin on GP27 (mux bank B).
pub type AdcBPin = AdcPin<Pin<Gpio27, FunctionSio<SioInput>, PullNone>>;

/// ADC pin on GP28 (master volume).
pub type AdcCPin = AdcPin<Pin<Gpio28, FunctionSio<SioInput>, PullNone>>;

/// Pin numbers for the matrix and mux control lines.
///
/// The HAL pin objects are configured in `main` and then dropped; their
/// hardware configuration (SIO function, direction, pull) stays in place. This
/// backend therefore only needs the numbers, and drives the shared SIO
/// registers directly, which is also the fastest option.
#[derive(Clone, Copy, Debug)]
pub struct MatrixPins {
    pub rows: [u8; 3],
    pub cols: [u8; 8],
    pub select: [u8; 4],
    /// Bank A enable (active low); bank B is driven by an inverter from the
    /// same pin. Bank C is tied enabled on the board.
    pub enable: u8,
}

/// Performance buttons that latch a switch when pressed.
const LATCHES: [(ButtonId, SwitchId); 2] = [
    (ButtonId::Arp, SwitchId::ArpEnabled),
    (ButtonId::Hold, SwitchId::Hold),
];

/// Read the whole SIO bank-0 input register.
#[inline(always)]
fn gpio_in() -> u32 {
    unsafe { (*pac::SIO::PTR).gpio_in().read().bits() }
}

/// Set or clear one SIO output pin.
#[inline(always)]
fn gpio_write(pin: u8, high: bool) {
    let sio = unsafe { &*pac::SIO::PTR };
    let mask = 1u32 << pin;
    if high {
        sio.gpio_out_set().write(|w| unsafe { w.bits(mask) });
    } else {
        sio.gpio_out_clr().write(|w| unsafe { w.bits(mask) });
    }
}

/// Which knob each mux channel drives.
///
/// Bank A is the VCO + mixer + VCF (16 channels); bank B is ENV/VCA + LFO +
/// controller + the bender (16 channels, with channels 14/15 carrying the
/// thumbstick's H and V wipers instead of slide pots). The selector channels
/// are read from the same mux inputs as the pots they replace; the ADC sees 0,
/// mid or 3V3.
/// The order below is the netlist's channel order (`hw/netlist.py`);
/// `hw/gen_pcb.py` places the panel, which groups the same controls by function.
pub const MUX_MAP: [[KnobId; 16]; 2] = [
    [
        KnobId::VcoRange,
        KnobId::VcoTune,
        KnobId::PulseWidth,
        KnobId::PwmMode,
        KnobId::PwmDepth,
        KnobId::PulseLevel,
        KnobId::SawLevel,
        KnobId::SubLevel,
        KnobId::SubWave,
        KnobId::NoiseLevel,
        KnobId::Cutoff,
        KnobId::Resonance,
        KnobId::EnvDepth,
        KnobId::ModDepth,
        KnobId::KeyFollow,
        KnobId::Hpf,
    ],
    [
        KnobId::VcaMode,
        KnobId::Attack,
        KnobId::Decay,
        KnobId::Sustain,
        KnobId::Release,
        KnobId::EnvTrig,
        KnobId::LfoRate,
        KnobId::LfoWave,
        KnobId::LfoPitch,
        KnobId::Volume,
        KnobId::Portamento,
        KnobId::PortaMode,
        KnobId::BendVco,
        KnobId::BendVcf,
        KnobId::BendX,
        KnobId::BendY,
    ],
];

/// Real panel scanner.
pub struct Rp2350Input {
    pins: MatrixPins,
    adc: Adc,
    adc_a: AdcAPin,
    adc_b: AdcBPin,
    adc_master: AdcCPin,
    cycles_per_us: u32,
    /// Debounced matrix state.
    stable: u64,
    /// Debounce counters, one per button.
    counters: [u8; ButtonId::COUNT],
    switches: SwitchState,
    knobs: KnobState,
    /// Bender push, read from auxiliary mux channel C2.
    bend_push: bool,
    /// Rotating channel index for the 8-channel-per-tick pot scan.
    mux_cursor: usize,
    /// The first poll scans all 32 channels so the boot patch survives.
    primed: bool,
}

impl Rp2350Input {
    pub fn new(
        pins: MatrixPins,
        adc: Adc,
        adc_a: AdcAPin,
        adc_b: AdcBPin,
        adc_master: AdcCPin,
        sys_freq: HertzU32,
    ) -> Self {
        Self {
            pins,
            adc,
            adc_a,
            adc_b,
            adc_master,
            cycles_per_us: sys_freq.to_Hz().div_ceil(1_000_000),
            stable: 0,
            counters: [0; ButtonId::COUNT],
            switches: SwitchState::EMPTY,
            knobs: KnobState::new(),
            bend_push: false,
            mux_cursor: 0,
            primed: false,
        }
    }

    /// Scan one 8x8 matrix pass. The 74HC138's active-low output pulls exactly
    /// one row low; a pressed key pulls its column low through the diode.
    #[inline(never)]
    fn scan_matrix(&mut self) {
        let mut raw = 0u64;
        for row in 0u8..8 {
            for (bit, pin) in self.pins.rows.iter().enumerate() {
                gpio_write(*pin, row & (1 << bit) != 0);
            }
            // 74HC138 + 10 k pull-ups + cable capacitance: 3 µs is ample.
            cortex_m::asm::delay(3 * self.cycles_per_us);
            let inputs = gpio_in();
            for (col, pin) in self.pins.cols.iter().enumerate() {
                if inputs & (1u32 << pin) == 0 {
                    raw |= 1u64 << (row * 8 + col as u8);
                }
            }
        }

        // Saturating debounce integrator at the 1 kHz poll rate.
        for index in 0..ButtonId::COUNT {
            let pressed = raw & (1u64 << index) != 0;
            let counter = &mut self.counters[index];
            if pressed {
                *counter = (*counter + 1).min(3);
            } else {
                *counter = counter.saturating_sub(1);
            }
            // Between the thresholds, retain the previous debounced state
            // through bounce.
            if *counter == 3 {
                self.stable |= 1u64 << index;
            } else if *counter == 0 {
                self.stable &= !(1u64 << index);
            }
        }
    }

    /// Latch performance buttons on their rising edge so holding one does not
    /// repeatedly toggle its switch.
    fn latch_switches(&mut self, rising: u64) {
        for (button, switch) in LATCHES {
            if rising & button.bit() != 0 {
                self.switches.toggle(switch);
            }
        }
    }

    /// Read one mux channel. `bank` 0 uses ADC0, bank 1 uses ADC1.
    fn read_mux(&mut self, bank: usize, channel: usize) -> u16 {
        for (bit, pin) in self.pins.select.iter().enumerate() {
            gpio_write(*pin, channel & (1 << bit) != 0);
        }
        // Bank A enable is active low; bank B gets the inverse through U9.
        gpio_write(self.pins.enable, bank != 0);
        // 10 k pot + mux Ron + 100 pF at the ADC: 2 µs is ample.
        cortex_m::asm::delay(2 * self.cycles_per_us);
        let mut sum = 0u32;
        for _ in 0..4 {
            let sample = if bank == 0 {
                self.adc.read(&mut self.adc_a)
            } else {
                self.adc.read(&mut self.adc_b)
            };
            sum += u32::from(sample.unwrap_or(2048));
        }
        (sum / 4) as u16
    }

    /// Read one channel of the auxiliary mux on ADC2. Its enable is tied low,
    /// and its output is separate from the A/B muxes.
    #[inline(never)]
    fn read_aux(&mut self, channel: usize) -> u16 {
        for (bit, pin) in self.pins.select.iter().enumerate() {
            gpio_write(*pin, channel & (1 << bit) != 0);
        }
        // C2's push switch is open when released, so its 100 k pull-up must
        // charge the shared 100 pF ADC capacitor (tau = 10 us). The other aux
        // channels are low-impedance pots and only need the normal 2 us.
        cortex_m::asm::delay(if channel == 2 { 24 } else { 2 } * self.cycles_per_us);
        let mut sum = 0u32;
        for _ in 0..4 {
            sum += u32::from(self.adc.read(&mut self.adc_master).unwrap_or(2048));
        }
        (sum / 4) as u16
    }

    /// Read one A/B mux channel as raw ADC counts. The board wiring makes 0 the
    /// bottom/player end of a slider and 4095 its top/far end.
    #[inline(never)]
    fn scan_channel(&mut self, index: usize) {
        let bank = index / 16;
        let channel = index % 16;
        let knob = MUX_MAP[bank][channel];
        let raw = self.read_mux(bank, channel);
        self.knobs.set_reading(
            knob,
            KnobReading {
                min: 0.0,
                max: 4095.0,
                value: f32::from(raw),
            },
        );
    }

    /// Scan eight A/B channels per 1 kHz tick (32 channels every 4 ms), except
    /// the first poll, which scans all 32 so the boot patch is not overwritten
    /// by zero-initialized readings. The three auxiliary channels are read
    /// every tick because they are global controls and the bender push.
    #[inline(never)]
    fn scan_knobs(&mut self) {
        if !self.primed {
            self.primed = true;
            for index in 0..32 {
                self.scan_channel(index);
            }
        } else {
            for offset in 0..8 {
                self.scan_channel((self.mux_cursor + offset) % 32);
            }
            self.mux_cursor = (self.mux_cursor + 8) % 32;
        }
        let master = self.read_aux(0);
        self.knobs.set_reading(
            KnobId::Master,
            KnobReading {
                min: 0.0,
                max: 4095.0,
                value: f32::from(master),
            },
        );
        let bpm = self.read_aux(1);
        self.knobs.set_reading(
            KnobId::Bpm,
            KnobReading {
                min: 0.0,
                max: 4095.0,
                value: f32::from(bpm),
            },
        );
        // C2 carries the bender push switch with a 100 k pull-up: 0 V pressed.
        // Use hysteresis to avoid a spurious press if the high-impedance
        // pull-up is still settling near midscale.
        let bend = self.read_aux(2);
        if bend < 1536 {
            self.bend_push = true;
        } else if bend > 2560 {
            self.bend_push = false;
        }
    }
}

impl PacopiInput for Rp2350Input {
    fn poll(&mut self) -> PanelState {
        let previous = self.stable;
        self.scan_matrix();
        let rising = self.stable & !previous;
        self.latch_switches(rising);
        self.scan_knobs();

        let mut panel = PanelState::new();
        panel.buttons = super::ButtonState::from_bits(self.stable);
        panel.switches = self.switches;
        panel.switches.set_on(SwitchId::BendLfo, self.bend_push);
        panel.knobs = self.knobs;
        panel
    }
}

/// The panel's total count, checked at compile time below.
const _: () = assert!(ButtonId::COUNT <= 64);
const _: () = assert!(PARAM_COUNT + 4 == KnobId::COUNT);
const _: () = assert!(MUX_MAP.len() == 2 && MUX_MAP[0].len() == 16);
