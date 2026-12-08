//! pacopi SH-ONE — RP2350 firmware.
//!
//! One 200 MHz RP2350 runs the whole instrument:
//!
//! * **PIO0 + DMA** shift MCP4921 frames at 48 kHz from the audio ring. The
//!   branchless DSP runs in the 1 kHz control loop, 48 samples at a time.
//! * **TIMER0 alarm 0** only wakes the 1 kHz control loop. **PIO1** captures
//!   external clock periods and reset edges without GPIO interrupts.
//! * **The main loop** polls at 1 kHz: scans the 8×8 key/button matrix (through
//!   a 74HC138 row decoder), reads 32 panel controls through two 74HC4067
//!   muxes plus master volume and BPM on a third, advances the
//!   sequencer/arpeggiator, renders 48 audio samples, and updates the two
//!   TLC59116 LED drivers at 60 Hz.
//! * **The bender** is a bare PS2-style thumbstick soldered flat on the board:
//!   its H wiper is X/pitch (mux bank B channel 14), its V wiper is Y/filter
//!   (channel 15), and its push switch is bank C channel 2 (active low).
//! * **The sync input** is the top-left 3.5 mm jack, buffered to GP21 (clock)
//!   and GP22 (reset); one clock edge advances one step.
//! * **USB CDC** is a debug/status console; the Pico 2 can be programmed and
//!   powered over micro-USB.
//!
//! No second MCU, codec or external DSP is required.

#![no_std]
#![no_main]

use core::cell::RefCell;
use cortex_m_rt::entry;
use critical_section::Mutex;
use fugit::{HertzU32, MicrosDurationU32, RateExtU32};
use panic_halt as _;

use hal::adc::{Adc, AdcPin};
use hal::clocks::{Clock, ClocksManager};
use hal::dma::DMAExt;
use hal::gpio::{FunctionI2c, FunctionPio0, FunctionPio1, PullNone, PullUp};
use hal::pio::{PIOBuilder, PIOExt, ShiftDirection};
use hal::pll::{PLLConfig, common_configs::PLL_USB_48MHZ, setup_pll_blocking};
use hal::timer::{Alarm, Alarm0, CopyableTimer0, Timer};
use hal::usb::UsbBus;
use hal::xosc::setup_xosc_blocking;
use pac::interrupt;
use rp235x_hal::{self as hal, pac};

use usb_device::class_prelude::*;
use usb_device::prelude::*;
use usbd_serial::SerialPort;

use pacopi::bank::Bank;
use pacopi::display::Ssd1306;
use pacopi::flash_store;
use pacopi::input::rp2350_input::{AdcAPin, AdcBPin, AdcCPin, MatrixPins, Rp2350Input};
use pacopi::input::{PacopiInput, PanelState};
use pacopi::leds::LedDriver;
use pacopi::output::rp2350_output::{RING_WORDS, Rp2350Output, ring_ptr};
use pacopi::output::{Output, OutputState};
use pacopi::state::State;

/// Pico 2 crystal.
const XTAL_HZ: u32 = 12_000_000;

/// Leaves headroom for PIO/DMA audio and the 1 kHz control workload at the
/// stock core voltage.
const SYS_HZ: u32 = 200_000_000;

/// Audio sample rate.
const AUDIO_HZ: u32 = 48_000;

const _: () = assert!(AUDIO_HZ == 48_000);
const _: () = assert!(CONTROL_HZ == 1_000);

/// Control rate.
const CONTROL_HZ: u32 = 1_000;

/// Target board, in the same form as the SDK's `PICO_BOARD=pico2`.
static BOARD: hal::binary_info::StringEntry = hal::binary_info::rp_pico_board(c"pico2");

#[unsafe(link_section = ".start_block")]
#[used]
static IMAGE_DEF: hal::block::ImageDef = hal::block::ImageDef::secure_exe();

#[unsafe(link_section = ".bi_entries")]
#[used]
static PICOTOOL_ENTRIES: [hal::binary_info::EntryAddr; 4] = [
    hal::binary_info::rp_cargo_bin_name!(),
    hal::binary_info::rp_cargo_version!(),
    hal::binary_info::rp_program_description!(c"pacopi SH-ONE: monophonic SH-101 voice"),
    BOARD.addr(),
];

/// The 1 kHz control alarm; it only paces the main loop.
static CONTROL_ALARM: Mutex<RefCell<Option<Alarm0<CopyableTimer0>>>> =
    Mutex::new(RefCell::new(None));

/// Wake the control loop every millisecond. Audio pacing is owned by PIO/DMA.
#[cortex_m_rt::interrupt]
fn TIMER0_IRQ_0() {
    critical_section::with(|cs| {
        if let Some(alarm) = CONTROL_ALARM.borrow_ref_mut(cs).as_mut() {
            alarm.clear_interrupt();
            let _ = alarm.schedule(MicrosDurationU32::from_ticks(1_000));
        }
    });
}

#[entry]
fn main() -> ! {
    let mut pac = pac::Peripherals::take().unwrap();
    let mut watchdog = hal::Watchdog::new(pac.WATCHDOG);

    // ---- 200 MHz from the 12 MHz crystal -------------------------------
    // 12 MHz / 1 * 100 = 1200 MHz VCO, / 6 = 200 MHz. The USB PLL stays 48 MHz.
    let xosc = setup_xosc_blocking(pac.XOSC, XTAL_HZ.Hz()).expect("xosc");
    watchdog.enable_tick_generation((XTAL_HZ / 1_000_000) as u16);
    let mut clocks = ClocksManager::new(pac.CLOCKS);
    let sys_pll = PLLConfig {
        vco_freq: HertzU32::MHz(1200),
        refdiv: 1,
        post_div1: 6,
        post_div2: 1,
    };
    let pll_sys = setup_pll_blocking(
        pac.PLL_SYS,
        xosc.operating_frequency(),
        sys_pll,
        &mut clocks,
        &mut pac.RESETS,
    )
    .expect("pll_sys");
    let pll_usb = setup_pll_blocking(
        pac.PLL_USB,
        xosc.operating_frequency(),
        PLL_USB_48MHZ,
        &mut clocks,
        &mut pac.RESETS,
    )
    .expect("pll_usb");
    clocks
        .reference_clock
        .configure_clock(&xosc, xosc.operating_frequency())
        .ok()
        .unwrap();
    clocks
        .system_clock
        .configure_clock(&pll_sys, pll_sys.operating_frequency())
        .ok()
        .unwrap();
    clocks
        .usb_clock
        .configure_clock(&pll_usb, pll_usb.operating_frequency())
        .ok()
        .unwrap();
    clocks
        .adc_clock
        .configure_clock(&pll_usb, pll_usb.operating_frequency())
        .ok()
        .unwrap();
    clocks
        .peripheral_clock
        .configure_clock(&clocks.system_clock, clocks.system_clock.freq())
        .ok()
        .unwrap();
    let sys_freq = clocks.system_clock.freq();
    debug_assert_eq!(sys_freq.to_Hz(), SYS_HZ);

    // ---- GPIO, ADC, matrix, muxes --------------------------------------
    let sio = hal::Sio::new(pac.SIO);
    let pins = hal::gpio::Pins::new(
        pac.IO_BANK0,
        pac.PADS_BANK0,
        sio.gpio_bank0,
        &mut pac.RESETS,
    );

    let adc = Adc::new(pac.ADC, &mut pac.RESETS);

    // Matrix rows (74HC138 A/B/C) and columns, then the mux select/enable
    // lines. Configure each pin through the HAL and drop the handle; the SIO
    // function, direction and pull stay programmed.
    let _ = pins.gpio0.into_push_pull_output();
    let _ = pins.gpio1.into_push_pull_output();
    let _ = pins.gpio2.into_push_pull_output();
    let _ = pins.gpio3.into_pull_up_input();
    let _ = pins.gpio4.into_pull_up_input();
    let _ = pins.gpio5.into_pull_up_input();
    let _ = pins.gpio6.into_pull_up_input();
    let _ = pins.gpio7.into_pull_up_input();
    let _ = pins.gpio8.into_pull_up_input();
    let _ = pins.gpio9.into_pull_up_input();
    let _ = pins.gpio10.into_pull_up_input();
    let _ = pins.gpio11.into_push_pull_output();
    let _ = pins.gpio12.into_push_pull_output();
    let _ = pins.gpio13.into_push_pull_output();
    let _ = pins.gpio14.into_push_pull_output();
    let _ = pins.gpio15.into_push_pull_output();
    let adc_a: AdcAPin = AdcPin::new(pins.gpio26.into_floating_input()).expect("adc0");
    let adc_b: AdcBPin = AdcPin::new(pins.gpio27.into_floating_input()).expect("adc1");
    let adc_master: AdcCPin = AdcPin::new(pins.gpio28.into_floating_input()).expect("adc2");

    let matrix = MatrixPins {
        rows: [0, 1, 2],
        cols: [3, 4, 5, 6, 7, 8, 9, 10],
        select: [11, 12, 13, 14],
        enable: 15,
    };

    // ---- I²C LED drivers -----------------------------------------------
    let sda = pins
        .gpio16
        .into_function::<FunctionI2c>()
        .into_pull_type::<PullUp>();
    let scl = pins
        .gpio17
        .into_function::<FunctionI2c>()
        .into_pull_type::<PullUp>();
    let i2c = hal::i2c::I2C::i2c0(
        pac.I2C0,
        sda,
        scl,
        400_000u32.Hz(),
        &mut pac.RESETS,
        sys_freq,
    );
    let mut leds = LedDriver::new(i2c);
    let mut display = Ssd1306::new();

    // ---- PIO audio: MCP4921 shifter + DMA ring -------------------------
    // GD18 SCK, GP19 MOSI, GP20 CS. PIO drives all three; DMA feeds framed
    // words from the audio ring, so no 48 kHz CPU interrupt is needed.
    let _ = pins
        .gpio18
        .into_function::<FunctionPio0>()
        .into_pull_type::<PullNone>();
    let _ = pins
        .gpio19
        .into_function::<FunctionPio0>()
        .into_pull_type::<PullNone>();
    let _ = pins
        .gpio20
        .into_function::<FunctionPio0>()
        .into_pull_type::<PullNone>();

    let audio_program = pio::pio_asm!(
        ".side_set 1",
        ".wrap_target",
        "set pindirs, 0b111 side 0",
        "pull side 0",
        "set pins, 0b000 side 0",
        "set x, 15 side 0",
        "bitloop:",
        "out pins, 1 side 0",
        "nop side 1",
        "jmp x-- bitloop side 0",
        "set pins, 0b100 side 0",
        ".wrap",
    );
    let (mut pio0, audio_sm0, _, _, _) = pac.PIO0.split(&mut pac.RESETS);
    let installed = pio0.install(&audio_program.program).expect("audio PIO");
    let (audio_sm, _, audio_tx) = PIOBuilder::from_installed_program(installed)
        .set_pins(18, 3)
        .out_pins(19, 1)
        .side_set_pin_base(18)
        .out_shift_direction(ShiftDirection::Left)
        .clock_divisor_fixed_point(78, 158)
        .build(audio_sm0);
    let _audio_sm = audio_sm.start();

    // ---- PIO sync capture: clock period and reset edges -----------------
    let _ = pins
        .gpio21
        .into_pull_down_input()
        .into_function::<FunctionPio1>();
    let _ = pins
        .gpio22
        .into_pull_down_input()
        .into_function::<FunctionPio1>();
    let sync_clock_program = pio::pio_asm!(
        ".wrap_target",
        "wait 0 gpio 21",
        // JMP X-- tests before decrementing: starting at zero would fall
        // straight through and report a phantom edge on an idle-low input.
        "mov x, ~null",
        "jmp low",
        "edge:",
        "mov isr, x",
        "push",
        // Keep decrementing through the high phase. Falling through from
        // high_check to low makes each phase take four cycles per count.
        "high:",
        "jmp x-- high_check [1]",
        // Re-arm after the 32-bit counter expires (about 86 seconds).
        "mov x, ~null",
        "high_check:",
        "jmp pin high [1]",
        "low:",
        "jmp pin edge [1]",
        "jmp x-- low [1]",
        // At counter expiry JMP X-- falls through; re-arm instead of
        // mistaking the expiry for an edge or leaving X stuck at zero.
        "mov x, ~null",
        "jmp low [1]",
        ".wrap",
    );
    let sync_reset_program = pio::pio_asm!(
        ".wrap_target",
        "wait 0 gpio 22",
        "wait 1 gpio 22",
        "push",
        "wait 0 gpio 22",
        ".wrap",
    );
    let (mut pio1, sync_sm0, sync_sm1, _, _) = pac.PIO1.split(&mut pac.RESETS);
    let installed = pio1
        .install(&sync_clock_program.program)
        .expect("clock PIO");
    let (clock_sm, mut clock_rx, _) = PIOBuilder::from_installed_program(installed)
        .jmp_pin(21)
        .build(sync_sm0);
    let _clock_sm = clock_sm.start();
    let installed = pio1
        .install(&sync_reset_program.program)
        .expect("reset PIO");
    let (reset_sm, mut reset_rx, _) = PIOBuilder::from_installed_program(installed).build(sync_sm1);
    let _reset_sm = reset_sm.start();

    // ---- DMA: ring -> PIO TX FIFO, paced by the PIO TX DREQ -------------
    let _dma = pac.DMA.split(&mut pac.RESETS);
    let dma_regs = unsafe { &*pac::DMA::ptr() };
    let dma_ch = dma_regs.ch(0);
    dma_ch
        .ch_read_addr()
        .write(|w| unsafe { w.bits(ring_ptr() as u32) });
    dma_ch.ch_trans_count().write(|w| unsafe {
        w.count().bits(0x0fff_ffff);
        // Do not let the DAC stream stop when a finite transfer count expires.
        w.mode().endless();
        w
    });
    dma_ch.ch_al1_ctrl().write(|w| unsafe {
        w.data_size()
            .bits(2)
            .incr_read()
            .bit(true)
            .incr_write()
            .bit(false)
            .treq_sel()
            .bits(audio_tx.dreq_value())
            // Wrap the incrementing source address, not the fixed PIO FIFO
            // destination. RING_SEL = 0 selects read-address wrapping.
            .ring_sel()
            .bit(false)
            // RING_SIZE is log2(bytes), not log2(u32 words). The DMA reader
            // and the CPU writer must wrap over the same 16 KiB region.
            .ring_size()
            .bits((RING_WORDS * core::mem::size_of::<u32>()).trailing_zeros() as u8)
            .en()
            .bit(true)
    });
    dma_ch
        .ch_al2_write_addr_trig()
        .write(|w| unsafe { w.bits(audio_tx.fifo_address() as u32) });

    // ---- 1 kHz control timer --------------------------------------------
    let mut timer = Timer::new_timer0(pac.TIMER0, &mut pac.RESETS, &clocks);
    let mut control_alarm = timer.alarm_0().expect("timer alarm");
    control_alarm.enable_interrupt();
    let _ = control_alarm.schedule(MicrosDurationU32::from_ticks(1_000));
    critical_section::with(|cs| {
        *CONTROL_ALARM.borrow_ref_mut(cs) = Some(control_alarm);
    });
    unsafe {
        cortex_m::peripheral::NVIC::unmask(hal::pac::Interrupt::TIMER0_IRQ_0);
    }

    // ---- USB CDC console ------------------------------------------------
    let usb_bus = UsbBusAllocator::new(UsbBus::new(
        pac.USB,
        pac.USB_DPRAM,
        clocks.usb_clock,
        true,
        &mut pac.RESETS,
    ));
    let mut serial = SerialPort::new(&usb_bus);
    let mut usb_dev = UsbDeviceBuilder::new(&usb_bus, UsbVidPid(0x16c0, 0x27dd))
        .strings(&[StringDescriptors::default()
            .manufacturer("pacopi")
            .product("pacopi SH-ONE")
            .serial_number("0001")])
        .unwrap()
        .device_class(usbd_serial::USB_CLASS_CDC)
        .build();

    // ---- load the saved bank -------------------------------------------
    let bank = flash_store::load().unwrap_or_else(Bank::factory);
    let mut state = State::with_bank(bank);
    let mut input = Rp2350Input::new(matrix, adc, adc_a, adc_b, adc_master);
    let panel: PanelState = input.poll();
    // The physical pots are wherever they were left; keep the loaded patch
    // until a pot actually moves (soft takeover in `State`).
    state.note_panel_synced(panel);
    state.update(panel);

    // ---- audio front-end ------------------------------------------------
    let mut output = Output::new(Rp2350Output::new());
    output.apply(OutputState::derive(&state));
    let mut audio = [2048u16; 48];

    // ---- 1 kHz control loop --------------------------------------------
    let mut next = timer.get_counter().ticks();
    let mut ticks: u32 = 0;
    let mut line = [0u8; 64];
    let mut last_line = 0u32;
    let mut last_clock_count = 0u32;
    loop {
        next = next.wrapping_add(1_000_000 / CONTROL_HZ as u64);
        while timer.get_counter().ticks() < next {
            cortex_m::asm::wfi();
        }

        // PIO1 pushes one cumulative counter value per clock edge and one
        // word per reset.
        let mut clock_edges = 0u32;
        let mut period_ticks = 0u32;
        while let Some(value) = clock_rx.read() {
            clock_edges = clock_edges.saturating_add(1);
            // X starts at u32::MAX and keeps running across edges. Each
            // rising-to-rising interval has one uncounted four-cycle loop,
            // so the delta between successive -X values is its loop count.
            let cumulative = value.wrapping_neg();
            let count = cumulative.wrapping_sub(last_clock_count);
            last_clock_count = cumulative;
            // The delta excludes the current edge's uncounted loop.
            period_ticks = count.saturating_add(1) / (SYS_HZ / CONTROL_HZ / 4);
        }
        let mut reset_edges = 0u32;
        while reset_rx.read().is_some() {
            reset_edges = reset_edges.saturating_add(1);
        }
        let has_sync = clock_edges > 0 || reset_edges > 0;

        let _ = usb_dev.poll(&mut [&mut serial]);
        let panel = input.poll();
        // Apply edges before the tick consumes onsets and decays gates. In
        // particular, a tied edge must arrive while the previous gate is on.
        if has_sync {
            state.external_sync(clock_edges, reset_edges, period_ticks);
        }
        state.tick(panel, 1.0 / CONTROL_HZ as f32);

        if state.save_requested {
            state.save_requested = false;
            // A failed write leaves the previous flash copy valid; `saved`
            // already holds the in-RAM image that LOAD restores.
            let _ = flash_store::save(&state.bank);
        }

        let derived = OutputState::derive(&state);
        output.apply(derived);
        output.render(&mut audio);

        if ticks.is_multiple_of(16) {
            leds.update(&state, &derived);
        }
        if ticks.is_multiple_of(200) {
            display.update(leds.i2c(), &state, &derived);
        }
        if ticks.wrapping_sub(last_line) >= CONTROL_HZ {
            last_line = ticks;
            let len = status_line(&mut line, ticks, derived.active_voices());
            let _ = serial.write(&line[..len]);
        }
        ticks = ticks.wrapping_add(1);
    }
}

/// `"shone <ticks> voices=<n>\r\n"` without allocation.
fn status_line(buf: &mut [u8; 64], ticks: u32, voices: usize) -> usize {
    const PREFIX: &[u8] = b"shone ";
    const MIDDLE: &[u8] = b" voices=";
    const SUFFIX: &[u8] = b"\r\n";
    let mut n = 0;
    for &b in PREFIX {
        buf[n] = b;
        n += 1;
    }
    n += write_u32(&mut buf[n..], ticks);
    for &b in MIDDLE {
        buf[n] = b;
        n += 1;
    }
    n += write_u32(&mut buf[n..], voices as u32);
    for &b in SUFFIX {
        buf[n] = b;
        n += 1;
    }
    n
}

/// Decimal format into `out`; no `alloc`.
fn write_u32(out: &mut [u8], value: u32) -> usize {
    if value == 0 {
        out[0] = b'0';
        return 1;
    }
    let mut digits = [0u8; 10];
    let mut len = 0;
    let mut v = value;
    while v > 0 {
        digits[len] = b'0' + (v % 10) as u8;
        v /= 10;
        len += 1;
    }
    for i in 0..len {
        out[i] = digits[len - 1 - i];
    }
    len
}
