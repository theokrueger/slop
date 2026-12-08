# pacopi turnkey assembly

This directory is the upload package for a mixed through-hole/SMT assembly
house. The board is 361.95 × 192.59 mm, 1.6 mm, two layers.

## Build the package

```sh
python3 hw/export_fab.py
```

Requires the routed `hw/kicad/pacopi.kicad_pcb`, KiCad 10's `kicad-cli`, and
`pcbnew`. It runs DRC, writes the assembly files, and produces:

```text
hw/assembly/fab/                 Gerbers (paste/Fab included), drill, BOM, CPL, exclusions, README
hw/assembly/pacopi-assembly.zip  upload this
```

The BOM and CPL are regenerated from `parts.csv`; do not edit the generated
CSVs by hand.

## What is assembled

**195 board references** are placed, including:

- all ICs, passives, LEDs, diodes and the 26 slide pots;
- the six mode selectors, octave switch and power switch;
- the thumbstick, audio jack and 20 LEDs;
- **U8**: two 1×20 female sockets for the Pico 2;
- **DS1**: one 1×4 female socket for the OLED module;
- **J4**: the top-left 3.5 mm sync jack, with its 74LVC2G17 Schmitt buffer
  (`U13`) and 0603 input network.

Everything placed is on the front. The back has only the seven foot markers.

## Not placed

| Refs | Reason |
|---|---|
| `SW1`–`SW55` | User supplies all 55 Cherry MX switches. The 55 MX footprints must stay empty. |
| `U8` module | User supplies the Pico 2. The board's `U8` pads receive the two 1×20 female sockets. |
| `C6` | **DNP.** Do not populate. Its 10 µF load is outside the MCP6002's stable capacitive-load range; `C4` filters the bias divider. |

If you only own the 32 key switches, source 23 more for the step and transport
positions; all 55 are excluded from assembly.

## Loose parts in the kit

| Part | Qty | Note |
|---|---:|---|
| Sullins `PREC020SAAN-RC` 1×20 male header | 2 | Solder to the user's Pico 2. |
| HESTORE `D096-12864-I2C-VG-WH` OLED module | 1 | VCC-first only; plug into the `DS1` socket after soldering. |
| 3M `SJ-5076` 8.0 × 2.8 mm bumper | 7 | Apply after assembly; fits the 10 mm rear silk ring. |

The BOM marks these as `Loose`; the CPL excludes them. Remove the loose lines
if the assembly house only quotes placed parts, and source them separately.

## BOM and CPL conventions

- `bom.csv`: `Designator,Comment,Footprint,Quantity,MPN,Manufacturer,Supplier,SupplierPart,Placement,Notes`.
- `cpl.csv`: `Designator,Mid X,Mid Y,Layer,Rotation`.
- `Mid X`/`Mid Y` are millimetres from the board's **lower-left** edge, with
  **Y up**. This is the common PCBWay/JLC convention, not KiCad's screen axis.
- Positions are **courtyard centres**. Rotations are KiCad counter-clockwise
  degrees. `Layer` is `Top` for every placed reference.
- Verify the rotation and placement in the assembly house's preview before
  approving the order. Polarized parts are called out below.

## Assembly notes

- **Mixed process:** SMD covers the TSSOP-28, SSOP-24, SOT-23-5, SOT-23-6,
  SOT-23, 0603 network and the sync jack; the rest is through-hole. Use the
  included `F.Paste` layer for the stencil, then hand- or wave-solder the
  through-hole parts.
- **Polarity:** LEDs have anode to +5 V; 1N4148 cathodes face the switch/row
  side; electrolytic pad 1 is positive; IC pin 1 follows the footprint mark.
- **Thermal reliefs:** through-hole GND pads have thermal reliefs. A few dense
  pads listed in `SOLID_GROUND_PADS` in `hw/route.py` stay solid because their
  routing leaves room for only one spoke. Use enough heat on those.
- **No fiducials, tooling holes or mounting holes.** Ask the assembler to
  panelize with rails/fiducials, or assemble on a carrier. The seven rear feet
  are adhesive; there are no standoffs.
- **Sync jack:** J4 is at the top left; tip = clock, ring = reset, sleeve =
  ground. U13 is the 74LVC2G17 Schmitt buffer; do not omit it.
- **Keep the tall parts straight:** the 26 PTA2043 pots, the seven C&K SP3T
  switches, the power toggle, the audio jack and the thumbstick are panel
  parts; check they sit square before soldering.
- **Do not wash installed modules:** the OLED module and Pico 2 are loose;
  leave them out of any wash.

## Ordering

Choose an assembly house that supports **mixed THT and SMT** and customer-
supplied parts. PCBWay is one option; a local full-service assembler works too.
Upload `pacopi-assembly.zip`, set the board quantity, and declare:

- `SW1`–`SW55` and the Pico 2 as **customer-supplied / do not place**;
- `U8` as **two 1×20 female sockets**, not a Pico module;
- `DS1` as a **1×4 female socket**, not the OLED module;
- `C6` as **DNP**;
- the OLED module, Pico headers and feet as **loose**.

Some distributors do not stock the OLED module, thumbstick or power switch.
If the assembler cannot source one, consign it rather than substituting:
the OLED must be VCC-first and the switch must be a 2-position ON-ON
`MTS-202-A2` with PC terminals.

## Acceptance check

After assembly, before fitting switches or the Pico:

1. Inspect for bridges, missing parts, reversed LEDs/diodes/electrolytics, and
   confirm `C6` is empty.
2. Check 5 V and 3.3 V rails for shorts and correct voltage.
3. Scan I²C: TLC59116 at 0x60/0x61, OLED at 0x3C.
4. Fit the Pico 2, flash the firmware, and check every pot, selector, key,
   step, transport and bender input. Feed a 1-pulse-per-step clock/reset into
   J4 and confirm external sync resumes internal after one second of silence.
5. Check audio at the jack with headphones; measure noise/DC before fitting
   the case or feet.
6. Apply the seven feet last.
