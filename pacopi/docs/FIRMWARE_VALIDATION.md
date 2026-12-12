# Pico 2 firmware acceptance

The fixed hardware pinout, supplies and components are unchanged. Host tests,
a cross-build and a UF2 conversion do not establish real-time or analog
performance on a board.

## Build and inspect

```sh
cargo sim-test --locked
cargo clippy --locked --target x86_64-unknown-linux-gnu \
  --no-default-features --features sim --all-targets -- -D warnings
cargo clippy --locked --release -- -D warnings
cargo build --locked --release
cargo fmt --all -- --check
node --test src/sim/page.test.mjs
python3 hw/audit.py
bash -n flash.sh
```

## Bench checks on the final hardware

1. **Boot and timing.** Boot from cold power and reset, then connect the USB
   CDC console. It reports peak regular control work (`max_us`) for the last
   reporting interval and cumulative `missed`, `underruns`, `audio_drops`, `dac_stalls`, `sync_overflows` and
   `save_errors` counters. Normal play should stay below 1,000 µs with margin
   and all counters at zero. Run a two-hour soak at 150 MHz with continuous
   audio, controls moving, LED activity and a changing OLED. On GP18–20 check
   16 MSB-first SCK pulses per CS frame, the MCP4921 control nibble `0x3`, and
   48,000 CS strobes/s (within crystal tolerance). Check key-to-audio latency
   with an oscilloscope; the nominal software queue is about two milliseconds
   in addition to scan, debounce and DSP time.
2. **Display and LEDs.** Check all 20 populated indicators and the seven OLED
   lines. With a suitable test fixture, exercise a missing OLED, a transient
   NACK and a stuck I²C bus. Key and sync handling and DAC output must keep
   running. Verify communication recovers when the fault is removed. Measure
   LED current and uniformity: the BOM's 3.3 kΩ IREF resistors target about
   5.7 mA in high-gain mode, below the TLC59116's specified 10 mA lower bound
   for that mode. The fixed resistors leave that a board acceptance item.
3. **Input and sync.** Sweep all sliders end-to-end, exercise selectors and
   chord rollover, and verify center/polarity and the joystick push switch.
   At J4 test 3.3 V and 5 V clock/reset sources, the first edge after boot and
   after a gap, clock then reset and the reverse inside one control interval,
   tight gates, ties across loop wrap, and fallback after a one-second clock
   gap. Simultaneous clock/reset edges take reset first.
4. **Flash.** Save during a sustained note; expect a short fade to silence,
   a mute during flash erase/program, then a fade back. This is not seamless
   recording: the firmware does not poll the panel while the ROM is busy.
   Reboot and load the saved bank. Repeat alternating saves, and use a power
   interruption fixture during erase/program to confirm an interrupted save
   leaves a valid prior bank. Reflashing the application must not erase the
   two reserved sectors.
5. **Audio path.** Probe DAC midscale at silence, then measure the line and
   headphone outputs under their intended loads. Check clean sustained notes,
   envelope release, the filter's high-cutoff/resonance range, and output
   noise with diagnostics and display traffic active. Check USB-only power
   and the expected supply range before sign-off.
