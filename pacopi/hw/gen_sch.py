#!/usr/bin/env python3
"""Generate a human-readable block schematic from a KiCad board netlist.

The board file is the single source of truth for references, values and nets.
`hw/gen_pcb.py` places that board and `hw/route.py` routes it, so this script
always has a current netlist to work from.  It does not redraw datasheet
internals: it groups components by function, uses real
KiCad symbols where available, and connects every pin with a short stub + named
label instead of long crossing wires.  That makes the netlist easy to read and
keeps ERC meaningful.

Requires `kicad-sch-api` and `pcbnew` (the latter comes from KiCad's system
Python). Create the project venv once, then use it:
    python3 -m venv --system-site-packages .venv
    .venv/bin/pip install -r hw/requirements.txt
    .venv/bin/python hw/gen_sch.py
"""

import sys
from collections import defaultdict
from pathlib import Path

try:
    import pcbnew
except ImportError:  # Debian/Ubuntu KiCad bindings
    sys.path.append("/usr/lib/python3/dist-packages")
    import pcbnew  # type: ignore[import-not-found]

try:
    from kicad_sch_api import create_schematic  # type: ignore[import-not-found]
    from kicad_sch_api.core.types import Point  # type: ignore[import-not-found]
except ImportError as exc:
    raise SystemExit("pip install kicad-sch-api") from exc

import silkscreen  # same directory; `python3 hw/gen_sch.py` puts it on the path

HERE = Path(__file__).resolve().parent
BOARD = HERE / "kicad" / "pacopi.kicad_pcb"
OUT = HERE / "kicad" / "pacopi.kicad_sch"

board = pcbnew.LoadBoard(str(BOARD))
footprints = list(board.GetFootprints())

GENERIC = "Connector_Generic:Conn_01x{:02d}"


def generic(n):
    return GENERIC.format(n)


def symbol_for(ref, value, fp):
    if ref.startswith("RV"):
        return "Device:R_Potentiometer"
    if ref.startswith("R"):
        return "Device:R"
    if ref.startswith("C"):
        return "Device:C_Polarized" if fp.startswith("CP_") else "Device:C"
    # DS1 is a 4-pin connector block, deliberately *not* the library's
    # ER-OLEDM0.91 symbol (drawn 1 GND / 2 VCC while the module on this board is
    # 1 VCC / 2 GND, so that symbol's pin names would contradict the nets). It
    # also must not fall into the diode catch-all below, which matches any ref
    # starting with "D".
    if ref == "DS1":
        return generic(4)
    if ref.startswith("D"):
        return "Device:D"
    if ref.startswith("LED"):
        return "Device:LED"
    if ref.startswith("Q"):
        return "Device:Q_PMOS"
    if ref == "J1":
        return generic(3)
    if ref == "J4":
        return generic(4)
    if ref == "SW65":
        return generic(6)
    if ref == "SW66":
        return generic(4)
    if ref in silkscreen.SELECTOR_PARTS:
        return generic(4)
    if ref.startswith("SW"):
        return "Switch:SW_Push"
    # Everything else is a generic connector with one pin per numbered pad:
    # the joystick's two pot rails, two wipers and push switch, and the
    # multi-pad ICs, whose schematic symbol is just their pin count.
    part = next(f for f in footprints if str(f.GetReference()) == ref)
    numbers = {str(p.GetNumber()) for p in part.Pads() if str(p.GetNumber())}
    return generic(len(numbers))


def pin_name(ref, number):
    if ref == "Q1":
        return {"1": "G", "2": "S", "3": "D"}.get(number, number)
    if ref == "J1":
        return {"T": "1", "R": "2", "S": "3"}.get(number, number)
    if ref == "J4":
        return {"T": "1", "R1": "2", "R2": "3", "S": "4"}.get(number, number)
    return number


sch = create_schematic("pacopi")
sch.set_paper_size("A0")
sch.set_title_block(
    title="pacopi SH-ONE — one instrument, 16-step focused-key sequencer",
    rev="2.0",
    company="",
    comments={1: "block schematic generated from the board netlist; labels carry the nets"},
)

# ---- functional placement -------------------------------------------------
slides = list(silkscreen.CHANNEL_REFS)
keys = [f"SW{i}" for i in range(1, 33)]
key_diodes = [f"D{i}" for i in range(1, 33)]
steps = [f"SW{i}" for i in range(33, 49)]
step_diodes = [f"D{i}" for i in range(33, 49)]
controls = [f"SW{i}" for i in range(49, 56)]
selectors = sorted(silkscreen.SELECTOR_PARTS)
control_diodes = [f"D{i}" for i in range(49, 58)]
leds = [f"LED{i}" for i in list(range(1, 17)) + list(range(27, 31))]
muxes = ["U6", "U7", "U12"]
tlc = ["U1", "U2"]
audio = ["U4", "U5", "U11", "J1"]
display = ["DS1"]
power = ["U8", "U9", "U10", "Q1", "SW65", "J3", "U3"]
assigned = set(slides + keys + key_diodes + steps + step_diodes + controls +
               selectors + control_diodes + leds + muxes + tlc + audio + power +
               display)
passives = [str(f.GetReference()) for f in footprints
            if str(f.GetReference()) not in assigned
            and not str(f.GetReference()).startswith("H")]


def add_ref(ref):
    fp = next(f for f in footprints if str(f.GetReference()) == ref)
    # Value is what a silkscreen prints: use the panel function for panel parts
    # (`hw/silkscreen.py`), the electrical value for everything else.
    value = silkscreen.function_label(ref, str(fp.GetValue()))
    fpname = f"{fp.GetFPID().GetLibNickname()}:{fp.GetFPID().GetLibItemName()}"
    return sch.components.add(symbol_for(ref, value, str(fp.GetFPID().GetLibItemName())),
                              ref, value, (50, 50), footprint=fpname)


components = {}
for ref in assigned | set(passives):
    try:
        components[ref] = add_ref(ref)
    except Exception as exc:
        raise SystemExit(f"cannot add {ref}: {exc}") from exc


def snap(v):
    return round(v / 1.27) * 1.27


def grid(refs, x0, y0, cols, dx, dy):
    for i, ref in enumerate(refs):
        c = components[ref]
        c.position = Point(snap(x0 + dx * (i % cols)), snap(y0 + dy * (i // cols)))


grid(slides, 50, 60, 16, 30, 45)
grid(keys, 50, 210, 16, 30, 45)
grid(key_diodes, 50, 310, 16, 30, 22)
grid(steps, 50, 420, 16, 30, 40)
grid(step_diodes, 50, 470, 16, 30, 22)
grid(controls, 50, 560, 8, 40, 35)
grid(control_diodes, 50, 610, 8, 40, 22)
grid(muxes, 650, 80, 1, 80, 100)
grid(tlc, 650, 400, 1, 80, 90)
grid(leds, 800, 400, 8, 28, 28)
for ref, x, y in [("U8", 900, 600), ("U9", 1050, 600), ("U3", 1050, 680),
                  ("U10", 900, 720), ("Q1", 950, 720), ("SW65", 1000, 720),
                  ("J3", 1060, 760), ("DS1", 1150, 720)]:
    components[ref].position = Point(snap(x), snap(y))
for ref, x, y in [("U4", 900, 400), ("U5", 900, 500), ("U11", 1050, 400),
                  ("J1", 1100, 600)]:
    components[ref].position = Point(snap(x), snap(y))
grid(passives, 950, 80, 8, 28, 28)

for text, x, y in [
    ("POTS + SELECTORS", 50, 40),
    ("KEYBOARD MATRIX", 50, 190),
    ("16-STEP SEQUENCER", 50, 400),
    ("MULTIPLEXERS", 650, 60),
    ("LED DRIVERS + LEDs", 650, 340),
    ("AUDIO", 650, 500),
    ("PICO / POWER / DECODER", 650, 600),
    ("DECOUPLING + PASSIVES", 950, 60),
]:
    sch.add_text(text, (x, y))

# ---- pin labels -----------------------------------------------------------
nets = defaultdict(list)
for fp in footprints:
    ref = str(fp.GetReference())
    if ref.startswith("H"):
        continue
    for pad in fp.Pads():
        num = str(pad.GetNumber())
        net = str(pad.GetNetname())
        # Mechanical/mounting pads and the jack's unused switch contacts are
        # not represented by the generic schematic symbols.
        if not num or num.upper() == "MP" or (ref == "J1" and num not in ("T", "R", "S")):
            continue
        pn = pin_name(ref, num)
        if not net or net == "NC":
            pos = sch.get_component_pin_position(ref, pn)
            if pos:
                sch._no_connects.add(pos)
            continue
        pos = sch.get_component_pin_position(ref, pn)
        if pos is None:
            continue
        nets[net].append((ref, pn, pos))

for net, pins in nets.items():
    if len(pins) < 2:
        for _, _, pos in pins:
            sch._no_connects.add(pos)
        continue
    for _, _, pos in pins:
        end = Point(pos.x + 5.08, pos.y)
        sch.add_wire(pos, end, grid_units=False)
        sch.add_label(net, end)

# Power flags make ERC treat the labelled rails as driven.
for i, net in enumerate(("GND", "+3V3", "+5V", "VSYS")):
    ref = f"#FLG{i + 1}"
    c = sch.components.add("power:PWR_FLAG", ref, "PWR_FLAG",
                           (snap(40), snap(40 + i * 20)))
    pos = sch.get_component_pin_position(ref, "1")
    if pos:
        end = Point(pos.x + 5.08, pos.y)
        sch.add_wire(pos, end, grid_units=False)
        sch.add_label(net, end)

sch.save(str(OUT))
# The schematic library API only knows Reference/Value/Footprint, so the part
# value (`10k LIN`, `MX2A`, ...) is added as a second silkscreen field here.
stats = silkscreen.apply_schematic(OUT)
print("saved", OUT, "components", len(components), "nets", len(nets),
      "labelled", len(silkscreen.LABELS), "parts", stats["part_added"])
