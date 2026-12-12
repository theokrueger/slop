//! The panel's shared, write-only I²C0 controller (GP16 SDA / GP17 SCL).
//!
//! Poll once per control tick. Each call can finish one write and start at
//! most one more; it never waits for a register, FIFO slot or bus condition.

use crate::display::{self, Ssd1306};
use crate::leds::{self, LedDriver};
use crate::output::OutputState;
use crate::state::State;

pub(crate) const FIFO_DEPTH: usize = 16;
const MAX_WRITE: usize = 2 * FIFO_DEPTH;
const LED_PERIOD_US: u32 = 16_000;
const DISPLAY_PERIOD_US: u32 = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelClient {
    Steps,
    Status,
    Display,
}

impl PanelClient {
    fn next(self) -> Self {
        match self {
            Self::Steps => Self::Status,
            Self::Status => Self::Display,
            Self::Display => Self::Steps,
        }
    }

    fn address(self) -> u8 {
        match self {
            Self::Steps => leds::ADDR_STEPS,
            Self::Status => leds::ADDR_STATUS,
            Self::Display => display::ADDR,
        }
    }
}

pub(crate) struct PanelWrite {
    client: PanelClient,
    bytes: [u8; MAX_WRITE],
    len: usize,
}

impl PanelWrite {
    pub(crate) fn new(client: PanelClient, prefix: &[u8], payload: &[u8]) -> Self {
        let len = prefix.len() + payload.len();
        assert!((1..=MAX_WRITE).contains(&len));
        let mut bytes = [0; MAX_WRITE];
        bytes[..prefix.len()].copy_from_slice(prefix);
        bytes[prefix.len()..len].copy_from_slice(payload);
        Self { client, bytes, len }
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

pub(crate) struct Delay(Option<(u32, u32)>);

impl Delay {
    pub(crate) const fn new() -> Self {
        Self(None)
    }

    pub(crate) fn wait(&mut self, now: u32, duration: u32) {
        self.0 = Some((now, duration));
    }

    pub(crate) fn ready(&mut self, now: u32) -> bool {
        if let Some((start, duration)) = self.0 {
            if now.wrapping_sub(start) < duration {
                return false;
            }
            self.0 = None;
        }
        true
    }
}

struct PanelSchedule {
    leds: LedDriver,
    display: Ssd1306,
    next_client: PanelClient,
    led_sample: Delay,
    display_sample: Delay,
}

impl PanelSchedule {
    const fn new() -> Self {
        Self {
            leds: LedDriver::new(),
            display: Ssd1306::new(),
            next_client: PanelClient::Steps,
            led_sample: Delay::new(),
            display_sample: Delay::new(),
        }
    }

    fn sample(&mut self, now: u32, state: &State, out: &OutputState) {
        if self.led_sample.ready(now) {
            self.leds.sample(state, out);
            self.led_sample.wait(now, LED_PERIOD_US);
        }
        if self.display_sample.ready(now) && self.display.sample(state, out) {
            self.display_sample.wait(now, DISPLAY_PERIOD_US);
        }
    }

    fn next_write(&mut self, now: u32) -> Option<PanelWrite> {
        for _ in 0..3 {
            let client = self.next_client;
            self.next_client = client.next();
            let write = match client {
                PanelClient::Steps => self.leds.steps.next_write(now, client),
                PanelClient::Status => self.leds.status.next_write(now, client),
                PanelClient::Display => self.display.next_write(now),
            };
            if write.is_some() {
                return write;
            }
        }
        None
    }

    fn complete(&mut self, now: u32, write: &PanelWrite, ok: bool) {
        match write.client {
            PanelClient::Steps => self.leds.steps.complete(now, write, ok),
            PanelClient::Status => self.leds.status.complete(now, write, ok),
            PanelClient::Display => self.display.complete(now, write, ok),
        }
    }
}

#[cfg(feature = "rp2350")]
pub use hardware::PanelI2c;

#[cfg(feature = "rp2350")]
mod hardware {
    use fugit::HertzU32;
    use rp235x_hal::gpio::bank0::{Gpio16, Gpio17};
    use rp235x_hal::gpio::{FunctionI2c, Pin, PullUp};
    use rp235x_hal::pac::{I2C0, RESETS};

    use super::*;

    const BUS_HZ: u32 = 400_000;
    // A 32-byte write needs at most two FIFO loads at a 1 kHz poll cadence.
    // Include target reconfiguration and margin for a delayed control tick.
    const WRITE_TIMEOUT_US: u32 = 6_000;
    const ABORT_GRACE_US: u32 = 2_000;

    type Sda = Pin<Gpio16, FunctionI2c, PullUp>;
    type Scl = Pin<Gpio17, FunctionI2c, PullUp>;

    pub struct PanelI2c {
        bus: WriteBus,
        schedule: PanelSchedule,
    }

    impl PanelI2c {
        /// Own I²C0 and GP16/17; configuration and device init begin in `poll`.
        pub fn new(i2c: I2C0, sda: Sda, scl: Scl, resets: &mut RESETS, sys_freq: HertzU32) -> Self {
            Self {
                bus: WriteBus::new(i2c, sda, scl, resets, sys_freq),
                schedule: PanelSchedule::new(),
            }
        }

        /// Advance the panel once per 1 kHz loop. `now_us` is the low word of
        /// the free-running microsecond timer, not the scheduled tick time.
        pub fn poll(&mut self, now_us: u32, resets: &mut RESETS, state: &State, out: &OutputState) {
            if let Some((write, ok)) = self.bus.poll(now_us, resets) {
                self.schedule.complete(now_us, &write, ok);
            }
            self.schedule.sample(now_us, state, out);
            if matches!(self.bus.phase, BusPhase::Idle)
                && let Some(write) = self.schedule.next_write(now_us)
            {
                self.bus.start(now_us, write);
            }
        }
    }

    #[derive(Clone, Copy)]
    enum BusPhase {
        ResetAsserted,
        ResetReleased,
        Idle,
        Disabling,
        Enabling,
        Sending,
        Aborting(u32),
    }

    struct ActiveWrite {
        write: PanelWrite,
        since: u32,
        queued: usize,
    }

    struct WriteBus {
        i2c: I2C0,
        _pins: (Sda, Scl),
        timing: BusTiming,
        phase: BusPhase,
        address: Option<u8>,
        active: Option<ActiveWrite>,
    }

    impl WriteBus {
        fn new(i2c: I2C0, sda: Sda, scl: Scl, resets: &mut RESETS, sys_freq: HertzU32) -> Self {
            let timing = BusTiming::new(sys_freq.to_Hz());
            resets.reset().modify(|_, w| w.i2c0().set_bit());
            Self {
                i2c,
                _pins: (sda, scl),
                timing,
                phase: BusPhase::ResetAsserted,
                address: None,
                active: None,
            }
        }

        fn start(&mut self, now: u32, write: PanelWrite) {
            let address = write.client.address();
            self.active = Some(ActiveWrite {
                write,
                since: now,
                queued: 0,
            });
            if self.address == Some(address) {
                self.phase = BusPhase::Enabling;
            } else {
                // IC_TAR is programmed only with the block confirmed disabled.
                self.i2c.ic_enable().write(|w| w.enable().disabled());
                self.phase = BusPhase::Disabling;
            }
            self.launch();
        }

        fn launch(&mut self) {
            if matches!(self.phase, BusPhase::Disabling) {
                if self.i2c.ic_enable_status().read().ic_en().bit_is_set() {
                    return;
                }
                let address = self.active.as_ref().unwrap().write.client.address();
                self.i2c
                    .ic_tar()
                    .write(|w| unsafe { w.ic_tar().bits(address.into()) });
                self.address = Some(address);
                self.i2c.ic_enable().write(|w| w.enable().enabled());
                self.phase = BusPhase::Enabling;
            }
            if self.i2c.ic_enable_status().read().ic_en().bit_is_set() {
                // Drop stale STOP/abort before the first command, not while a
                // transaction is running. TX_ABRT holds the FIFO flushed until
                // cleared, so a NACK racing with a refill can't restart it.
                self.i2c.ic_clr_intr().read();
                self.phase = BusPhase::Sending;
                self.refill();
            }
        }

        fn refill(&mut self) {
            let active = self.active.as_mut().unwrap();
            let free = FIFO_DEPTH - self.i2c.ic_txflr().read().txflr().bits() as usize;
            let end = (active.queued + free).min(active.write.len);
            for index in active.queued..end {
                self.i2c.ic_data_cmd().write(|w| {
                    w.stop().bit(index + 1 == active.write.len);
                    unsafe { w.dat().bits(active.write.bytes[index]) }
                });
            }
            active.queued = end;
        }

        fn poll(&mut self, now: u32, resets: &mut RESETS) -> Option<(PanelWrite, bool)> {
            match self.phase {
                BusPhase::ResetAsserted => {
                    if resets.reset_done().read().i2c0().bit_is_clear() {
                        resets.reset().modify(|_, w| w.i2c0().clear_bit());
                        self.phase = BusPhase::ResetReleased;
                    }
                }
                BusPhase::ResetReleased => {
                    if resets.reset_done().read().i2c0().bit_is_set() {
                        self.timing.configure(&self.i2c);
                        self.phase = BusPhase::Idle;
                    }
                }
                BusPhase::Idle => {}
                BusPhase::Disabling | BusPhase::Enabling => {
                    if self.expired(now) {
                        self.reset(resets);
                        return self.finish(false);
                    }
                    self.launch();
                }
                BusPhase::Sending => {
                    let raw = self.i2c.ic_raw_intr_stat().read();
                    if raw.stop_det().bit_is_set() {
                        let status = self.i2c.ic_status().read();
                        if status.mst_activity().bit_is_clear() {
                            if status.tfe().bit_is_clear() {
                                // An unexpected STOP must not leave queued
                                // commands for the next target.
                                self.reset(resets);
                                return self.finish(false);
                            }
                            // STOP can also follow a NACK, including on the
                            // final byte. Sample errors after observing idle.
                            let flags = self.i2c.ic_raw_intr_stat().read();
                            let active = self.active.as_ref().unwrap();
                            let ok = active.queued == active.write.len
                                && flags.tx_abrt().bit_is_clear()
                                && flags.tx_over().bit_is_clear();
                            // Explicitly release the FIFO on abort, then clear STOP.
                            if flags.tx_abrt().bit_is_set() {
                                self.i2c.ic_clr_tx_abrt().read();
                            }
                            self.i2c.ic_clr_intr().read();
                            self.phase = BusPhase::Idle;
                            return self.finish(ok);
                        }
                    }
                    if self.expired(now) {
                        // Try a clean STOP first. ABORT itself can stall if a
                        // line is held low; its grace period is also bounded.
                        self.i2c.ic_enable().modify(|_, w| w.abort().set_bit());
                        self.phase = BusPhase::Aborting(now);
                        return self.finish(false);
                    }
                    if raw.stop_det().bit_is_clear()
                        && raw.tx_abrt().bit_is_clear()
                        && raw.tx_over().bit_is_clear()
                    {
                        self.refill();
                    }
                }
                BusPhase::Aborting(since) => {
                    if now.wrapping_sub(since) >= ABORT_GRACE_US
                        || (self.i2c.ic_enable().read().abort().bit_is_clear()
                            && self.i2c.ic_status().read().mst_activity().bit_is_clear())
                    {
                        self.reset(resets);
                    }
                }
            }
            None
        }

        fn expired(&self, now: u32) -> bool {
            now.wrapping_sub(self.active.as_ref().unwrap().since) >= WRITE_TIMEOUT_US
        }

        fn finish(&mut self, ok: bool) -> Option<(PanelWrite, bool)> {
            self.active.take().map(|active| (active.write, ok))
        }

        fn reset(&mut self, resets: &mut RESETS) {
            resets.reset().modify(|_, w| w.i2c0().set_bit());
            self.address = None;
            self.phase = BusPhase::ResetAsserted;
        }
    }

    struct BusTiming {
        high: u16,
        low: u16,
        hold: u16,
        spike: u8,
    }

    impl BusTiming {
        fn new(sys_hz: u32) -> Self {
            // Same fast-mode timings as rp235x-hal's controller constructor.
            let period = (sys_hz + BUS_HZ / 2) / BUS_HZ;
            let low = period * 3 / 5;
            let high = period - low;
            let hold = sys_hz * 3 / 10_000_000 + 1; // 300 ns SDA hold
            assert!((8..=u16::MAX as u32).contains(&low));
            assert!((8..=u16::MAX as u32).contains(&high));
            assert!(hold <= low - 2);
            Self {
                high: high as u16,
                low: low as u16,
                hold: hold as u16,
                spike: (low / 16).max(1) as u8,
            }
        }

        fn configure(&self, i2c: &I2C0) {
            // At reset IC_ENABLE is clear; poll RAW_INTR_STAT without IRQs.
            i2c.ic_intr_mask().write(|w| unsafe { w.bits(0) });
            i2c.ic_con().modify(|_, w| {
                w.master_mode().enabled();
                w.speed().fast();
                w.ic_10bitaddr_master().clear_bit();
                w.ic_slave_disable().slave_disabled();
                w.ic_restart_en().enabled()
            });
            unsafe {
                i2c.ic_fs_scl_hcnt()
                    .write(|w| w.ic_fs_scl_hcnt().bits(self.high));
                i2c.ic_fs_scl_lcnt()
                    .write(|w| w.ic_fs_scl_lcnt().bits(self.low));
                i2c.ic_sda_hold()
                    .modify(|_, w| w.ic_sda_tx_hold().bits(self.hold));
                i2c.ic_fs_spklen()
                    .write(|w| w.ic_fs_spklen().bits(self.spike));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_round_robin_and_nack_backoff_do_not_stall_other_devices() {
        let mut panel = PanelSchedule::new();
        let mut state = State::new();
        let out = OutputState::derive(&state);
        let mut now = 0;
        panel.sample(now, &state, &out);

        for (client, address) in [
            (PanelClient::Steps, 0x60),
            (PanelClient::Status, 0x61),
            (PanelClient::Display, 0x3C),
        ] {
            let write = panel.next_write(now).unwrap();
            assert_eq!(write.client, client);
            assert_eq!(write.client.address(), address);
            now += (write.len.div_ceil(FIFO_DEPTH) as u32) * 1_000;
            panel.complete(now, &write, client != PanelClient::Steps);
        }

        let mut status_writes = 0;
        let mut display_bytes = 0;
        while now < 100_000 {
            if now >= LED_PERIOD_US {
                state.transpose = 1;
            }
            panel.sample(now, &state, &out);
            let Some(write) = panel.next_write(now) else {
                now += 1_000;
                continue;
            };
            match write.client {
                PanelClient::Steps => assert!(now >= 51_000),
                PanelClient::Status => {
                    status_writes += 1;
                    if status_writes == 4 {
                        // The change is serviced promptly even mid-frame.
                        assert!(now <= LED_PERIOD_US + 2_000);
                        assert!((1..128 * 8).contains(&display_bytes));
                    }
                }
                PanelClient::Display if write.bytes()[0] == 0x40 => {
                    display_bytes += write.len - 1;
                }
                PanelClient::Display => {}
            }
            now += (write.len.div_ceil(FIFO_DEPTH) as u32) * 1_000;
            panel.complete(now, &write, write.client != PanelClient::Steps);
        }
        assert_eq!(status_writes, 4); // LEDOUT, gain, first and changed PWM
        assert_eq!(display_bytes, 128 * 8);
        panel.sample(DISPLAY_PERIOD_US, &state, &out);
        let write = panel.next_write(DISPLAY_PERIOD_US).unwrap();
        assert_eq!(write.client, PanelClient::Steps); // unchanged OLED also skipped
        panel.complete(DISPLAY_PERIOD_US + 1_000, &write, false);
        assert!(panel.next_write(DISPLAY_PERIOD_US + 1_000).is_none());
    }

    #[test]
    fn panel_delays_wrap_the_low_timer_word() {
        let mut delay = Delay::new();
        delay.wait(u32::MAX - 9, 20);
        assert!(!delay.ready(9));
        assert!(delay.ready(10));
        assert!(delay.ready(11));
    }
}
