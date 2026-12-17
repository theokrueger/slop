//! pacopi SH-ONE — RP2350 firmware.
//!
//! One 150 MHz RP2350 runs the whole instrument:
//!
//! * **PIO0 + DMA** shift MCP4921 frames at 48 kHz from the audio ring. The
//!   branchless DSP runs in the 1 kHz control loop, 48 samples at a time.
//! * **TIMER0 alarm 0** wakes the 1 kHz loop at absolute deadlines. **PIO1**
//!   timestamps external clock and reset edges in order.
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
use fugit::RateExtU32;
use panic_halt as _;

use hal::adc::{Adc, AdcPin};
use hal::clocks::{Clock, ClocksManager};
use hal::dma::DMAExt;
use hal::gpio::{FunctionI2c, FunctionPio0, FunctionPio1, PullNone, PullUp};
use hal::pio::{Buffers, PIOBuilder, PIOExt, PinDir, PinState, ShiftDirection};
use hal::pll::{
    common_configs::{PLL_SYS_150MHZ, PLL_USB_48MHZ},
    setup_pll_blocking,
};
use hal::timer::{Alarm, Alarm0, CopyableTimer0, Instant, Timer};
use hal::usb::UsbBus;
use hal::xosc::setup_xosc_blocking;
use pac::interrupt;
use rp235x_hal::{self as hal, pac};

use usb_device::class_prelude::*;
use usb_device::prelude::*;
use usbd_serial::SerialPort;

use pacopi::bank::Bank;
use pacopi::flash_store;
use pacopi::input::rp2350_input::{AdcAPin, AdcBPin, AdcCPin, MatrixPins, Rp2350Input};
use pacopi::input::sync::{self, Capture};
use pacopi::input::{PacopiInput, PanelState};
use pacopi::output::rp2350_output::{BLOCK_WORDS, RING_WORDS, Rp2350Output, ring_ptr};
use pacopi::output::{Output, OutputState};
use pacopi::panel_i2c::PanelI2c;
use pacopi::state::State;

/// Pico 2 crystal.
const XTAL_HZ: u32 = 12_000_000;

/// Rated RP2350 system clock at stock voltage.
const SYS_HZ: u32 = 150_000_000;
const CONTROL_HZ: u32 = pacopi::dsp::CONTROL_RATE as u32;
const CONTROL_US: u64 = 1_000_000 / CONTROL_HZ as u64;
const AUDIO_HZ: u32 = pacopi::dsp::SAMPLE_RATE as u32;
const DAC_CLOCK_DIV: u16 = 25;
const DAC_FRAME_CYCLES: u32 = 125;
const SYNC_SAMPLES_PER_TICK: u32 = SYS_HZ / CONTROL_HZ / sync::SAMPLE_CYCLES;

const _: () = assert!(DAC_CLOCK_DIV as u32 * DAC_FRAME_CYCLES * AUDIO_HZ == SYS_HZ);
const _: () = assert!(BLOCK_WORDS as u32 * CONTROL_HZ == AUDIO_HZ);
const _: () = assert!(SYNC_SAMPLES_PER_TICK * CONTROL_HZ * sync::SAMPLE_CYCLES == SYS_HZ);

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
        }
    });
}

#[entry]
fn main() -> ! {
    let mut pac = pac::Peripherals::take().unwrap();
    let mut watchdog = hal::Watchdog::new(pac.WATCHDOG);

    // ---- 150 MHz from the 12 MHz crystal -------------------------------
    // Use the Pico 2's standard system and USB/ADC PLL configurations.
    let xosc = setup_xosc_blocking(pac.XOSC, XTAL_HZ.Hz()).expect("xosc");
    watchdog.enable_tick_generation((XTAL_HZ / 1_000_000) as u16);
    let mut clocks = ClocksManager::new(pac.CLOCKS);
    let pll_sys = setup_pll_blocking(
        pac.PLL_SYS,
        xosc.operating_frequency(),
        PLL_SYS_150MHZ,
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
    let mut panel_i2c = PanelI2c::new(pac.I2C0, sda, scl, &mut pac.RESETS, sys_freq);

    // ---- PIO audio: MCP4921 shifter + DMA ring -------------------------
    // GP18 SCK, GP19 MOSI, GP20 CS. PIO drives all three; DMA feeds framed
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
        .into_pull_type::<PullUp>();

    // 11 + 1 + 1 + (16 × 6) + 16 = 125 PIO cycles per frame. The
    // integer clock divider locks the 48 kHz DAC to the 1 kHz producer;
    // it cannot drift by a fraction of a sample each second.
    let audio_program = pio::pio_asm!(
        ".side_set 1",
        ".wrap_target",
        "pull side 0 [10]",
        "set pins, 0b000 side 0",
        "set x, 15 side 0",
        "bitloop:",
        "out pins, 1 side 0 [1]",
        "nop side 1 [1]",
        "jmp x-- bitloop side 0 [1]",
        "set pins, 0b100 side 0 [15]",
        ".wrap",
    );
    let (mut pio0, audio_sm0, _, _, _) = pac.PIO0.split(&mut pac.RESETS);
    let installed = pio0.install(&audio_program.program).expect("audio PIO");
    let (mut audio_sm, _, audio_tx) = PIOBuilder::from_installed_program(installed)
        .set_pins(18, 3)
        .out_pins(19, 1)
        .side_set_pin_base(18)
        .out_shift_direction(ShiftDirection::Left)
        .clock_divisor_fixed_point(DAC_CLOCK_DIV, 0)
        .build(audio_sm0);
    // Keep CS inactive, even if the first PULL has to wait for DMA.
    audio_sm.set_pins([
        (18, PinState::Low),
        (19, PinState::Low),
        (20, PinState::High),
    ]);
    audio_sm.set_pindirs([
        (18, PinDir::Output),
        (19, PinDir::Output),
        (20, PinDir::Output),
    ]);

    // ---- PIO sync capture: clock period and reset edges -----------------
    let _ = pins
        .gpio21
        .into_pull_down_input()
        .into_function::<FunctionPio1>();
    let _ = pins
        .gpio22
        .into_pull_down_input()
        .into_function::<FunctionPio1>();
    // One FIFO preserves ordering even when both inputs change between
    // control ticks. This samples both pins every 12 cycles on either path;
    // a counter wrap adds one cycle once per 2^32 samples. The initial word
    // is a baseline, then only level changes are reported.
    let sync_program = pio::pio_asm!(
        ".wrap_target",
        "mov isr, null",
        "in pins, 2",
        "mov y, isr",
        "push noblock",
        "mov x, ~null",
        "sample:",
        "mov osr, x",
        "mov isr, null",
        "in pins, 2",
        "mov x, isr",
        "jmp x!=y changed",
        "mov x, osr [5]",
        "jmp x-- sample",
        "jmp sample",
        "changed:",
        "mov y, x",
        "mov isr, ~osr",
        "in y, 2",
        "push noblock",
        "mov x, osr [1]",
        "jmp x-- sample",
        "jmp sample",
        ".wrap",
    );
    let (mut pio1, sync_sm0, _, _, _) = pac.PIO1.split(&mut pac.RESETS);
    let installed = pio1.install(&sync_program.program).expect("sync PIO");
    let sync_entry = installed.wrap_target();
    let (sync_sm, mut sync_rx, _) = PIOBuilder::from_installed_program(installed)
        .in_pin_base(21)
        .in_shift_direction(ShiftDirection::Left)
        .buffers(Buffers::OnlyRx)
        .build(sync_sm0);
    let mut sync_sm = sync_sm.start();
    let sync_regs = unsafe { &*pac::PIO1::ptr() };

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
    let _audio_sm = audio_sm.start();

    // ---- 1 kHz control timer --------------------------------------------
    let mut timer = Timer::new_timer0(pac.TIMER0, &mut pac.RESETS, &clocks);
    let mut control_alarm = timer.alarm_0().expect("timer alarm");
    control_alarm.enable_interrupt();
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
    let mut serial = SerialPort::new_with_store(&usb_bus, [0u8; 128], [0u8; 256]);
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
    let mut state = State::with_physical_bank(bank);
    let mut input = Rp2350Input::new(matrix, adc, adc_a, adc_b, adc_master, sys_freq);
    let panel: PanelState = input.poll();
    // Start pickup at the real slider positions, without moving the stored
    // values. Fixed selectors, volume and tempo follow the panel immediately.
    state.note_panel_synced(panel);
    state.update(panel);

    // ---- audio front-end ------------------------------------------------
    let mut output = Output::new(Rp2350Output::new());
    let mut audio = [2048u16; BLOCK_WORDS];

    // ---- 1 kHz control loop --------------------------------------------
    let mut next = timer.get_counter().ticks() + CONTROL_US;
    let mut ticks = 0u32;
    let mut line = [0u8; 224];
    let mut last_line = 0u32;
    let mut sync = Capture::default();
    let mut sync_overflows = 0u32;
    let mut dac_stalls = 0u32;
    audio_tx.clear_stalled_flag();
    let mut missed = 0u32;
    let mut max_work_us = 0u32;
    let mut save_errors = 0u32;
    let mut pending_save: Option<(u64, Bank)> = None;
    loop {
        wait_until(&timer, next);
        let started = timer.get_counter().ticks();
        // Don't run a burst of ADC/debounce polls on the same physical
        // sample or flood the DMA ring after a delayed tick.
        let skipped = (started - next) / CONTROL_US;
        missed = missed.wrapping_add(skipped as u32);
        next += (skipped + 1) * CONTROL_US;
        // A long gap can wrap the DMA cursor; reset well before a full lap.
        if skipped >= 4 {
            output.backend_mut().recover_after_long_pause();
        }

        // Consume at most one FIFO's worth of work per tick. On overflow
        // parts of the sequence are unknowable: discard it and rebaseline.
        let mut changes = [0; 8];
        let mut count = 0;
        for change in &mut changes {
            let Some(word) = sync_rx.read() else { break };
            *change = word;
            count += 1;
        }
        if sync_regs.fdebug().read().rxstall().bits() & 1 != 0 {
            // Pause before clearing; otherwise an older snapshot could
            // arrive after a live GPIO baseline and look like a false edge.
            let mut stopped = sync_sm.stop();
            stopped.clear_fifos();
            sync_regs.fdebug().write(|w| unsafe { w.rxstall().bits(1) });
            sync_regs
                .ctrl()
                .modify(|_, w| unsafe { w.sm_restart().bits(1) });
            stopped.exec_instruction(pio::Instruction {
                operands: pio::InstructionOperands::JMP {
                    condition: pio::JmpCondition::Always,
                    address: sync_entry,
                },
                delay: 0,
                side_set: None,
            });
            sync = Capture::default();
            sync_sm = stopped.start();
            sync_overflows = sync_overflows.wrapping_add(1);
        } else {
            for word in &changes[..count] {
                let edges = sync.observe(*word, started / CONTROL_US, SYNC_SAMPLES_PER_TICK);
                if edges.clock || edges.reset {
                    // If both rise on the same sample, apply reset first.
                    state.external_sync(
                        u32::from(edges.clock),
                        u32::from(edges.reset),
                        edges.period,
                    );
                }
            }
        }

        let _ = usb_dev.poll(&mut [&mut serial]);
        let panel = input.poll();
        state.tick(panel, 1.0 / CONTROL_HZ as f32);

        if pending_save.is_none()
            && let Some(bank) = state.save_requested.take()
        {
            output.backend_mut().fade_to_silence(true);
            // Give the ramp and queued DAC frames time to reach the output.
            pending_save = Some((started + 6 * CONTROL_US, bank));
        }

        let derived = OutputState::derive(&state);
        output.apply(derived);
        output.render(&mut audio);

        panel_i2c.poll(timer.get_counter_low(), &mut pac.RESETS, &state, &derived);
        if audio_tx.has_stalled() {
            audio_tx.clear_stalled_flag();
            dac_stalls = dac_stalls.wrapping_add(1);
        }
        max_work_us = max_work_us.max((timer.get_counter().ticks() - started) as u32);
        if ticks.wrapping_sub(last_line) >= CONTROL_HZ {
            last_line = ticks;
            let len = status_line(
                &mut line,
                &[
                    (b"shone ", ticks),
                    (b" voices=", derived.active_voices() as u32),
                    (b" max_us=", max_work_us),
                    (b" missed=", missed),
                    (b" underruns=", output.backend().underruns()),
                    (b" audio_drops=", output.backend().dropped_words()),
                    (b" dac_stalls=", dac_stalls),
                    (b" sync_overflows=", sync_overflows),
                    (b" save_errors=", save_errors),
                ],
            );
            let _ = serial.write(&line[..len]);
            max_work_us = 0;
        }
        ticks = ticks.wrapping_add(1);

        if let Some((deadline, bank)) = pending_save.as_ref()
            && started >= *deadline
        {
            // ROM erase/program pauses the CPU, not PIO/DMA. Do not let the
            // DAC replay the last ring contents while the flash is busy.
            output.backend_mut().mute();
            // Allow the current frame and four TX FIFO words to drain.
            cortex_m::asm::delay(SYS_HZ / AUDIO_HZ * 6);
            let ok = flash_store::save(bank);
            if !ok {
                save_errors = save_errors.wrapping_add(1);
            }
            state.complete_save(*bank, ok);
            pending_save = None;
            output.backend_mut().reprime();
            output.backend_mut().fade_to_silence(false);
            next = timer.get_counter().ticks() + CONTROL_US;
        }
    }
}

/// Arm a one-shot alarm before sleeping. Masking IRQ delivery across the
/// clock check and WFI closes the race where the handler could clear the
/// alarm just before sleep. A pending enabled NVIC interrupt still wakes WFI.
fn wait_until(timer: &Timer<CopyableTimer0>, deadline: u64) {
    if timer.get_counter().ticks() >= deadline {
        return;
    }
    critical_section::with(|cs| {
        CONTROL_ALARM
            .borrow_ref_mut(cs)
            .as_mut()
            .expect("control alarm")
            .schedule_at(Instant::from_ticks(deadline))
            .expect("near-term control deadline");
    });
    while cortex_m::interrupt::free(|_| {
        if timer.get_counter().ticks() >= deadline {
            false
        } else {
            cortex_m::asm::wfi();
            true
        }
    }) {}
}

/// Format the USB diagnostics without allocation.
fn status_line(buf: &mut [u8; 224], fields: &[(&[u8], u32)]) -> usize {
    let mut len = 0;
    for &(label, value) in fields {
        buf[len..len + label.len()].copy_from_slice(label);
        len += label.len();
        len += write_u32(&mut buf[len..], value);
    }
    buf[len..len + 2].copy_from_slice(b"\r\n");
    len + 2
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
