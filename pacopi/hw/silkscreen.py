#!/usr/bin/env python3
"""Panel silkscreen labels: what every part is called and what it does.

The schematic is generated from the board, so the board's footprint *value*
fields are what a silkscreen prints. That makes the generic values the board
generator used ("10k slide", "3mm", "MX-F2") useless on a panel. This module is
the single source of truth for the replacement:

| Field | Meaning | Printed on the panel |
| --- | --- | --- |
| `Reference` | designator | no (fab and schematic only) |
| `Value` | what the control does | `CUTOFF` |
| `Part` | electrical identity | no (schematic assembly field only) |

so a control reads `CUTOFF` and nothing else: the panel belongs to a player,
who does not need the designator.

`Value` is the function because that is what a player reads on the panel.
`Part` (`10k LIN`, `MX2A`, `YELLOW 3MM DIFFUSED`) is kept as a schematic
property for
assembly, but it is not printed on the board. Everything not listed here
(resistors, capacitors, diodes, ICs) keeps its electrical value or part number
as its `Value`: those are not read by a player and their value is already their
identity.

The lists below are keyed by reference, so they follow the parts wherever the
panel lays them out; the order here only decides how the schematic reads:

* sliders are the mux order in `src/input/rp2350_input` (`MUX_MAP`) followed by
  master and BPM,
* keys are `KEY_NAMES` in `src/input/panel.rs`,
* the 16 step LEDs and the 4 status LEDs are the `lamps.rs` channel order.

Usage:
    python3 hw/silkscreen.py                    # rewrite the generated schematic
    python3 hw/silkscreen.py path/to/file.kicad_sch
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
SCHEMATIC = HERE / "kicad" / "pacopi.kicad_sch"

# The 32 mux channels, in `MUX_MAP` order. Most are slide pots; the
# three-position selectors are SW67..SW72. RV31/32 are master and BPM; the
# bender axes are the joystick (J3), not slide pots.
CHANNEL_REFS = [
    "RV1", "RV2", "RV3", "SW67", "RV5",
    "RV6", "RV7", "RV8", "SW68", "RV10",
    "RV11", "RV12", "RV13", "RV14", "RV15", "RV16",
    "SW69", "RV18", "RV19", "RV20", "RV21", "SW70",
    "RV23", "SW71", "RV25",
    "RV26", "RV27", "SW72", "RV29", "RV30", "RV31", "RV32",
]

# Labels in the same channel order. All six are C&K SP3T selectors; VCA mode
# uses two of the three positions.
SLIDERS = [
    "VCO RANGE",
    "VCO TUNE",
    "PULSE WIDTH",
    "PWM MODE",
    "PWM DEPTH",
    "PULSE",
    "SAW",
    "SUB",
    "SUB WAVE",
    "NOISE",
    "CUTOFF",
    "RESONANCE",
    "ENV DEPTH",
    "MOD DEPTH",
    "KEY FOLLOW",
    "HPF",
    "VCA MODE",
    "ATTACK",
    "DECAY",
    "SUSTAIN",
    "RELEASE",
    "ENV TRIG",
    "LFO RATE",
    "LFO WAVE",
    "LFO PITCH",
    "PATCH LEVEL",
    "PORTAMENTO",
    "PORTA MODE",
    "BEND VCO",
    "BEND VCF",
    "MASTER VOL",
    "BPM",
]

# Same order as KEY_NAMES, lowest key first.
KEYS = [
    "F2", "F#2", "G2", "G#2", "A2", "A#2", "B2", "C3", "C#3", "D3", "D#3",
    "E3", "F3", "F#3", "G3", "G#3", "A3", "A#3", "B3", "C4", "C#4", "D4",
    "D#4", "E4", "F4", "F#4", "G4", "G#4", "A4", "A#4", "B4", "C5",
]

STEPS = [f"STEP {i}" for i in range(1, 17)]

# SW49..SW55, in the schematic's order.
TRANSPORT = ["SAVE", "LOAD", "PLAY", "ARP", "HOLD", "TRANSPOSE", "CLEAR"]

# Status LEDs, chip 0x61 OUT10..13: the four live transport/state lamps.
# The instrument-select/enable, SAVE, LOAD and RECORD channels are not populated.
STATUS_LEDS = ["PLAY", "ARP", "HOLD", "TRANSPOSE"]
STATUS_LED_REFS = [27, 28, 29, 30]

# ref -> (function printed as Value, part printed as Part)
LABELS: dict[str, tuple[str, str]] = {}

SELECTOR_PARTS = {
    "SW67": "SP3T",
    "SW68": "SP3T",
    "SW69": "SP3T",
    "SW70": "SP3T",
    "SW71": "SP3T",
    "SW72": "SP3T",
}
for _ref, _name in zip(CHANNEL_REFS, SLIDERS, strict=True):
    LABELS[_ref] = (_name, SELECTOR_PARTS.get(_ref, "10k LIN"))
for _i, _name in enumerate(KEYS, start=1):
    LABELS[f"SW{_i}"] = (_name, "MX2A")
for _i, _name in enumerate(STEPS, start=1):
    LABELS[f"SW{_i + len(KEYS)}"] = (_name, "MX2A")
for _i, _name in enumerate(TRANSPORT, start=len(KEYS) + len(STEPS) + 1):
    LABELS[f"SW{_i}"] = (_name, "MX2A")
LABELS["SW65"] = ("POWER", "DPDT 2-POS")
LABELS["SW66"] = ("OCTAVE", "SP3T")
for _i, _name in enumerate(STEPS, start=1):
    LABELS[f"LED{_i}"] = (_name, "YELLOW 3MM DIFFUSED")
# LED27..LED30 map to the four populated status outputs on U2.
for _ref, _name in zip(STATUS_LED_REFS, STATUS_LEDS, strict=True):
    LABELS[f"LED{_ref}"] = (_name, "YELLOW 3MM DIFFUSED")
LABELS["J1"] = ("AUDIO OUT", "3.5MM STEREO")
# The jack prints two right-aligned lines on the panel, which a schematic
# `Value` cannot carry (a newline in the field corrupts the netlist property),
# so the panel text lives here and the schematic keeps the short Value.
JACK_LABEL = "MONO\nAUDIO OUT"
LABELS["J3"] = ("BENDER", "PS2 THUMBSTICK")
LABELS["DS1"] = ("DISPLAY", "SSD1306 4PIN")

FUNCTIONS = {ref: func for ref, (func, _part) in LABELS.items()}

def function_label(ref: str, fallback: str) -> str:
    """The `Value` to print for `ref`, or `fallback` for unlabelled parts."""
    return FUNCTIONS.get(ref, fallback)


# ---- schematic rewriting ---------------------------------------------------


def _blocks(text: str, head: str) -> list[tuple[int, int]]:
    """Balanced-paren blocks starting at each occurrence of `head`."""
    spans = []
    for match in re.finditer(re.escape(head), text):
        start = match.start()
        depth = 0
        index = start
        while index < len(text):
            char = text[index]
            if char == "(":
                depth += 1
            elif char == ")":
                depth -= 1
                if depth == 0:
                    spans.append((start, index + 1))
                    break
            elif char == '"':
                index += 1
                while index < len(text) and text[index] != '"':
                    if text[index] == "\\":
                        index += 1
                    index += 1
            index += 1
    return spans


def _property_span(block: str, name: str) -> tuple[int, int] | None:
    head = f'(property "{name}"'
    found = _blocks(block, head)
    return found[0] if found else None


def _string_of(prop: str, name: str) -> str:
    match = re.match(rf'\(property "{re.escape(name)}" "([^"]*)"', prop)
    if match is None:
        raise ValueError(f"no {name} property in {prop[:60]!r}")
    return match.group(1)


def _with_string(prop: str, name: str, value: str) -> str:
    return re.sub(
        rf'(\(property "{re.escape(name)}" ")[^"]*(")',
        lambda m: m.group(1) + value + m.group(2),
        prop,
        count=1,
    )


def _placed_property(prop: str, name: str, value: str) -> str:
    """Rename an existing property block and add it beside the original."""
    prop = _with_string(prop, "Value", value)
    prop = prop.replace('(property "Value"', f'(property "{name}"', 1)
    at = re.search(r"\(at ([-\d.]+) ([-\d.]+) ([-\d.]+)\)", prop)
    if at:
        try:
            x = float(at.group(1))
            y = float(at.group(2))
            rot = float(at.group(3))
        except ValueError:
            return prop
        # Stack the part value next to the function text.
        if rot % 180 == 90:
            x += 2.54
        else:
            y += 2.54
        prop = prop.replace(
            at.group(0), f"(at {x:g} {y:g} {at.group(3)})", 1
        )
    return prop


def apply_schematic(path: Path) -> dict[str, int]:
    """Set `Value` to the panel function and add a `Part` property."""
    text = path.read_text()
    stats = {"value": 0, "part_added": 0, "part_updated": 0}

    # Instance blocks are the ones indented by one tab; lib_symbols are deeper.
    for start, end in reversed(_blocks(text, '\n\t(symbol\n')):
        block = text[start:end]
        match = re.match(r'\n\t\(symbol\n\t\t\(lib_id', block)
        if not match:
            continue
        ref_match = re.search(r'\(property "Reference" "([^"]+)"', block)
        if not ref_match:
            continue
        ref = ref_match.group(1)
        if ref not in LABELS:
            continue

        function, part = LABELS[ref]
        value_span = _property_span(block, "Value")
        if value_span is None:
            continue
        value_prop = block[value_span[0] : value_span[1]]
        if _string_of(value_prop, "Value") != function:
            value_prop = _with_string(value_prop, "Value", function)
            block = block[: value_span[0]] + value_prop + block[value_span[1] :]
            # The replacement changed the length, so recompute the span before
            # anything is inserted at its end.
            value_span = (value_span[0], value_span[0] + len(value_prop))
            stats["value"] += 1

        part_span = _property_span(block, "Part")
        if part_span is None:
            new_prop = _placed_property(value_prop, "Part", part)
            insert_at = value_span[1]
            block = block[:insert_at] + "\n\t\t" + new_prop + block[insert_at:]
            stats["part_added"] += 1
        else:
            part_prop = block[part_span[0] : part_span[1]]
            if _string_of(part_prop, "Part") != part:
                block = (
                    block[: part_span[0]]
                    + _with_string(part_prop, "Part", part)
                    + block[part_span[1] :]
                )
                stats["part_updated"] += 1

        text = text[:start] + block + text[end:]

    path.write_text(text)
    return stats


def main(argv: list[str]) -> int:
    path = Path(argv[1]) if len(argv) > 1 else SCHEMATIC
    stats = apply_schematic(path)
    print(
        f"{path.name}: {stats['value']} values, "
        f"{stats['part_added']} parts added, "
        f"{stats['part_updated']} parts updated "
        f"({len(LABELS)} labelled parts)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
