# pacopi SH-ONE

A one-part, monophonic, SH-101-inspired synthesizer. The same Rust DSP and
instrument logic run on an RP2350 (Raspberry Pi Pico 2) and in a browser-controlled
host simulator.

The panel PCB is generated and routed; the enclosure has not been designed.
See [`hw/README.md`](hw/README.md) for fabrication and assembly.

## Quick start

```sh
cargo sim                         # panel and audio at http://127.0.0.1:8080
cargo sim-test                    # host unit tests
cargo build                       # RP2350 firmware
cargo run                         # build UF2, then flash a mounted RP2350
```

Firmware builds require the `thumbv8m.main-none-eabihf` Rust target installed
for the same toolchain Cargo uses; a distro Rust earlier on `PATH` can shadow
rustup. Flashing requires `picotool`; hold **BOOTSEL** while connecting the Pico 2, then run
`cargo run` or copy the resulting UF2 to the RP2350 volume. To build a UF2
without a board attached, use `cargo run --release -- --uf2-only`.

The simulator listens on every interface by default and has no authentication.
Use loopback on an untrusted network:

```sh
cargo sim -- 127.0.0.1:8080
cargo sim -- --bank my.bank
```

Render audio without a browser, then inspect its levels and spectrum:

```sh
cargo sim -- --render demo.wav 4
python3 hw/measure_audio.py demo.wav
```

The browser requires a user gesture before starting audio. Press **AUDIO ON**
or touch a panel control. The Rust backend renders 48 kHz mono PCM; Web Audio
schedules the stream and drives the scope. **FIT**, **1:1**, and **PCB PARTS**
help compare the browser panel with the physical layout. The simulator can also
download the current bank as **BANK.BIN**.

## Instrument

- Pulse, saw, sub-octave and noise sources; resonant four-pole low-pass and
  non-resonant high-pass filters.
- ADSR/VCA, LFO, portamento, pitch/filter bending, transpose and master volume.
- Up/down/up-down/random arpeggiator with hold and a 1–4 octave range.
- A 16-step sequencer with notes, rests and a global 40–240 BPM control.
  The bank format preserves accent flags, but playback does not apply them.
- One CRC-protected patch/sequence bank. The simulator uses `pacopi.bank` by
  default; firmware keeps an A/B pair in the top 8 KiB of flash.
- 32 keys (F2–C5), 26 slide pots, six mode selectors, a two-axis thumbstick,
  16 step buttons/LEDs, transport controls and an I²C OLED.
- A top-left **1-pulse-per-step clock/reset input**; the sequencer falls back
  to its internal BPM one second after the external clock stops.

### Play and edit on hardware

Start with **MASTER VOL** low, play a key, and bring the level up. To arpeggiate,
tap **ARP** and play a chord; tap **HOLD** to keep it playing after you let go.

| Button | Tap (acts on release) | Hold for 0.6 seconds |
| --- | --- | --- |
| **ARP** | Toggle the arpeggiator | Cycle Up, Down, Up/Down, Random |
| **HOLD** | Toggle the key latch | Cycle the arpeggiator range from 1 to 4 octaves |
| **TRANSPOSE** | Cycle Low, Mid, High (−1, 0, +1 octave) | Advance key transpose by one semitone (0–11, then wraps) |

A long press shows the new setting on the OLED and does not also perform the
short action, even when you release the button.

To write a pattern, play and release a key to make it the focused note, then
press the step buttons where you want it. Press a step again with that same
note focused to make it a rest. Focus a different key and press an occupied
step to replace its note. The step LEDs are dim for other notes, brighter for
the focused note, and dark for rests except when the brightest LED marks the
playhead. Steps outside the loop stay dark and are not editable on the
hardware. **PLAY** starts or stops the loop; **CLEAR** erases all step notes.
**CLEAR** and **LOAD** drop any active sequencer gate so the note releases
normally.

Press **SAVE** and wait for **SAVED** on the OLED: it appears only after the
flash write is verified. Audio briefly mutes during the write. If the OLED
shows **SAVE FAILED**, **LOAD** still recalls the previous saved bank.
At power-on and after **LOAD**, a continuous patch slider leaves the recalled
value alone until you move it to or across that value; it then takes control.
The six mode selectors, **MASTER VOL** and **BPM** always follow their physical
positions, even after **LOAD**. The simulator can recall the saved positions
of its virtual controls instead.

The hardware step buttons enter notes and rests. In the browser, open
**SIMULATOR · SEQUENCE, EXTRAS & OUTPUT** for **LEN** and **GATE**. Ties are
edited only through the simulator API. For example, with notes in the first
two steps, `/control?seq.1.tie.1=1` ties the second step to the first (step
indices start at zero).

## Architecture

```text
src/input/       panel inventory, input trait, hardware and simulator backends
src/state/       patches, keys, hold, arpeggiator and sequencer logic
src/output/      engineering-unit parameters, PIO/DMA DAC ring and backends
src/dsp/         shared 48 kHz synthesis and 12-bit DAC quantization
src/bank.rs      versioned, CRC-protected persistent state
src/sim/         HTTP server and browser panel
src/main.rs      RP2350 firmware
hw/              netlist, PCB/schematic generators, routing and BOM
```

`State::tick` runs at 1 kHz. `OutputState::derive` converts panel state to
engineering units; the shared `Engine` renders 48 samples per tick. PIO0 and
DMA own the 48 kHz DAC timing with roughly two milliseconds of queued audio.
PIO1 captures clock and reset in order. OLED and LED transfers advance without
waiting in the control loop. Firmware and web output use the same 12-bit
quantizer, so there is no separate browser synth.

The browser panel gets control metadata from `/panel` and physical geometry
from `/board`. Other endpoints are `/state`, `/control`, `/audio.wav`, `/bank`,
`/bank.json`, and `/health`. For example:

```text
/control?knob.cutoff=0.4&button.play=1
```

Malformed control pairs are ignored.

## PCB workflow

```sh
python3 hw/gen_pcb.py             # placement and connectivity
python3 hw/route.py --passes 20   # autoroute, then fill GND on both layers
python3 hw/gen_web_layout.py      # update the browser's physical layout
python3 hw/export_fab.py          # Gerbers, BOM/CPL, turnkey assembly zip
python3 hw/audit.py               # cross-check netlist, firmware and pinouts
python3 hw/gen_pcb.py --check     # verify placement matches the generator
kicad-cli pcb drc --severity-all hw/kicad/pacopi.kicad_pcb
```

The generated `.kicad_pcb` and `.kicad_sch` files are intentionally gitignored.
Regenerating placement discards routing, so rerun `hw/route.py` afterward.
The router also removes and refills existing GND zones. Audio/bias passives
stay in the audio cluster, and the filled ground planes provide short return
paths without adding parts.

Schematic generation uses the Python environment described in
`hw/requirements.txt`:

```sh
.venv/bin/python hw/gen_sch.py
kicad-cli sch erc --severity-all hw/kicad/pacopi.kicad_sch
```

## Verification

```sh
cargo sim-test
cargo clippy --target x86_64-unknown-linux-gnu \
  --no-default-features --features sim --bin sim -- -D warnings
ruff check hw
python3 hw/audit.py
python3 hw/gen_pcb.py --check
kicad-cli pcb drc --severity-all hw/kicad/pacopi.kicad_pcb
```

The firmware uses the Pico 2's rated 150 MHz clock. Software tests and DRC do
not replace board measurements. See
[firmware acceptance](docs/FIRMWARE_VALIDATION.md) for USB diagnostics and
the timing, audio, I²C, sync and flash checks to run on a built board.

## Ordering

Use [`hw/BOM.md`](hw/BOM.md) for ICs, passives, connectors and the Pico 2,
mechanicalkeyboards.com for 55 Cherry MX2A-L1NN switches, and SparkFun
`COM-09032` (or the bare stick from an Adafruit 512 kit) for the thumbstick.
The BOM also pins the VCC-first OLED module, the `MTS-202-A2` PC-mount power
switch, and 8 mm 3M `SJ-5076` feet. Run `python3 hw/export_fab.py` for the
turnkey Gerber/BOM/CPL zip; it excludes the user-supplied MX switches and Pico 2
and marks the loose/plug-in parts. See [`hw/assembly/README.md`](hw/assembly/README.md).
The case, keycaps and knobs are not yet production-ready.
