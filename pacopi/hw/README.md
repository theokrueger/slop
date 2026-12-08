# pacopi SH-ONE hardware

A 361.95 × 192.59 mm, two-layer panel PCB for one Raspberry Pi Pico 2. All
components except the seven rear foot markers are on the front; parts are
inserted from the front and soldered from the back. The enclosure is not yet
designed.

The board carries 26 slide pots, six mode selectors, 55 MX switches, an SP3T
octave switch, 20 LEDs, a bare PS2-style thumbstick, a four-pin SSD1306 OLED,
a 3.5 mm output jack, and a top-left 3.5 mm clock/reset input. Support electronics include three CD74HC4067 analog
muxes, a 74HC138 matrix decoder, two TLC59116 LED drivers, an MCP4921 DAC, an
MCP6002 filter/bias buffer, an LM386 headphone amplifier, and an MCP1700 3.3 V
LDO.

[`BOM.md`](BOM.md) and [`BOM.csv`](BOM.csv) contain ordering information.
Manufacturer references are archived in [`datasheets/`](datasheets/).

## Generate and check

```sh
python3 hw/gen_pcb.py                 # placement, nets, outline and silkscreen
python3 hw/route.py --passes 20      # tracks, vias and filled GND planes
python3 hw/audit.py                  # firmware/datasheet/netlist consistency
python3 hw/gen_pcb.py --check        # deterministic placement check
python3 hw/gen_web_layout.py         # browser geometry from the placement
kicad-cli pcb drc --severity-all hw/kicad/pacopi.kicad_pcb
```

`gen_pcb.py` intentionally writes no copper. Running it again discards tracks,
vias and zones; rerun `route.py` before fabrication. `route.py` requires Java
and the KiCad Freerouting plugin (`FREEROUTING_JAR` overrides discovery). It
adds GND pours to both copper layers after routing, gives through-hole pads
thermal reliefs for hand soldering, removes isolated islands, and verifies that
both fills are nonempty. A few dense pads listed in `SOLID_GROUND_PADS` in
`route.py` stay solid because they cannot fit two spokes. Existing GND pours are replaced on each run.

The schematic and PCB files are generated and gitignored. Regenerate the
schematic and check it with:

```sh
.venv/bin/python hw/gen_sch.py
kicad-cli sch erc --severity-all hw/kicad/pacopi.kicad_sch
```

`hw/netlist.py` is the connectivity source. `hw/silkscreen.py` supplies panel
labels from firmware control names. The generator checks placement, courtyard
overlap, pad positions and net assignments; `audit.py` additionally checks
firmware mappings, IC pinouts, power, LED/diode polarity, ADC settling
capacitors and output-jack wiring.

## Turnkey assembly

```sh
python3 hw/export_fab.py
```

This writes `hw/assembly/fab/` and `hw/assembly/pacopi-assembly.zip`: Gerbers
(including paste and fab layers), drill, DRC report, BOM, CPL, exclusions and
assembly instructions.
The BOM/CPL source is [`assembly/parts.csv`](assembly/parts.csv).

Assembly excludes the user-supplied `SW1`–`SW55` MX switches and Pico 2, and
leaves `C6` DNP. `U8` is two 1×20 female sockets; `DS1` is a 1×4 female socket.
The OLED module, Pico headers and seven feet are loose. See
[`assembly/README.md`](assembly/README.md) for the upload checklist.

## Audio and noise

```text
MCP4921 → AC coupling → two RC low-pass sections → MCP6002 → LM386 → jack
                              ↑
                    buffered/filtered 1.65 V bias
```

The DAC runs at 48 kHz with 12-bit samples. Two 10 kΩ/1 nF sections form the
reconstruction filter. The MCP6002 buffers the filtered signal and the mid-rail
bias; C4 filters the divider. **C6 is DNP**: its 10 µF load is directly on the
unity-gain buffer, outside the MCP6002's stable capacitive-load range. Fit C6
only with a series isolation resistor after bench verification. The LM386 input
divider keeps full-scale output within its 5 V swing. Separate 22 Ω tip/ring
resistors make a mono TS plug safe in the stereo jack.

Noise-sensitive layout is deliberate:

- R7–R11 and R14–R16 sit directly above the DAC/filter/amplifier cluster, not
  in the panel-wide resistor row. This keeps the high-impedance `BIAS`,
  `BIAS_DIV`, filter and LM386 nodes short.
- Filled GND copper on both layers provides nearby return paths and reduces
  loop area. Through-hole pads use thermal reliefs for hand soldering; SMD pads
  stay solid. The dense exceptions are listed in `SOLID_GROUND_PADS` in
  `route.py`; their routing leaves room for only one spoke.
- Every IC has local decoupling, each ADC mux output has a settling capacitor,
  and the bias rail has bulk filtering. Keep these parts close when changing
  placement.
- Do not split the ground plane under digital signals. If more noise reduction
  is needed after board measurements, improve ADC_VREF filtering or add ground
  stitching only where DRC and return paths allow it; those changes should be
  driven by measurements rather than added blindly.

## Sync input

J4 at the top left is a 3.5 mm stereo jack: **tip = clock**, **ring = reset**,
sleeve = ground. It expects **one rising edge per step**; reset is a rising
edge that returns the sequence to step 0. The input passes through a 1 k/100 nF
network and one half of the 74LVC2G17 Schmitt buffer (U13); its 3.3 V output
drives GP21 (clock) and GP22 (reset). PIO1 measures the clock period and
captures reset edges in hardware. The buffer inputs tolerate 5 V.

PIO0 and DMA shift the DAC frames at 48 kHz; the 1 kHz control loop renders
48 samples per tick into the DMA ring. The firmware uses external clock edges
while they arrive and for one second after the last one, then falls back to the
internal BPM. PLAY still enables the
sequencer; external clock edges only advance it while PLAY is on. There is no
run/stop input on this jack. Bank C's mux enable is tied low, and the bender
push switch moved to bank C channel 2, which is what freed GP21/GP22.

## Power

The Pico 2's micro-USB connector is the only power/data input. VSYS feeds Q1 and
the power switch; switched 5 V powers the LED anodes and LM386, and U10 supplies
3.3 V to the pots, muxes, DAC, op-amp, OLED and LED-driver logic. ADC_VREF uses
the same 3.3 V rail as the pots, making control readings ratiometric.

Use a 5 V, 1 A supply. With USB connected and the panel switched off, the
Pico's ADC_VREF network can back-feed the switched rail, so “off” is not a true
zero-volt state. Disconnect USB before assembly or rework.

**Fit only a two-position ON-ON DPDT power switch with PC terminals
(`MTS-202-A2`).** The TME `TSM202A2` is the equivalent orderable part. A
three-position ON-NONE-ON part leaves the Pico running in its centre position
while peripheral power is removed.

## Assembly-critical details

- **OLED:** use a VCC-first module: **1 +3V3, 2 GND, 3 SCL, 4 SDA**, address
  0x3C. A confirmed part is HESTORE `D096-12864-I2C-VG-WH`
  (27.3 × 27.8 × 3.7 mm); Addicore `AD304` with **Pinout A** is a US alternate.
  Do not fit a GND-first module.
- **Pico 2:** solder male headers to the module and plug it into the two board
  sockets. Its USB connector overhangs the top edge. The panel uses the
  external LDO, not the Pico's 3V3 output.
- **Matrix diodes:** the cathode band faces the switch/row side; the anode faces
  the column. The firmware mapping and physical pin order are checked by
  `audit.py`.
- **Thumbstick:** solder the bare stick directly to J3. Pads 1–3 are the
  vertical pot, 4–6 the horizontal pot, and 7–8 the push switch. The four
  housing tabs use non-plated holes. Verify axis direction on the built unit.
- **LEDs:** anodes go to +5 V and cathodes to the TLC59116 outputs.
- **C6:** leave unpopulated. C4 already filters the buffered bias divider; a
  direct 10 µF load can destabilize the MCP6002. If output filtering is needed,
  add a series resistor before C6 and verify with a scope.
- **Sync jack:** J4 is the top-left 3.5 mm jack; tip is clock, ring is reset,
  sleeve is ground. Fit U13 and the 0603 network; do not substitute a 5 V-only
  input without the buffer.
- **SMD parts:** two TSSOP-28 drivers, three SSOP-24 muxes, one SOT-23-5
  inverter, one SOT-23-6 Schmitt buffer, one SOT-23 P-FET, the sync jack and
  its 0603 network require flux and bridge inspection. Remaining passives are
  through-hole.
- **Feet:** seven 3M `SJ-5076` bumpers (8.0 × 2.8 mm) fit the rear H1–H7
  markers; the 56-pack is enough for eight boards. There are no mounting holes.

## Panel geometry

The two upper control bands follow the firmware's control groups. The support
parts occupy the upper-right farm, the Pico overhangs the top edge, and the
OLED sits below it. The bender/octave block and 16-step row sit above the
32-key bed.

The keybed uses 19.05 mm switch pitch. White keycaps are 1.5u **deep**
(28.575 mm), black caps are 1u deep (19.05 mm), and black cap fronts meet the
white cap backs. “1.5u” describes depth, not key width. Local STEP bodies and
their coordinate conventions are documented in [`3dshapes/README.md`](3dshapes/README.md).

## Remaining physical validation

DRC and netlist audits do not establish acoustic noise, thermal performance,
headphone level, bender calibration, keycap fit, stackup, or enclosure fit.
Validate those on a prototype before ordering a production run.
