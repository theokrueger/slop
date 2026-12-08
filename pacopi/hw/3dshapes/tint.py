"""Give the local STEP bodies a material colour.

The CAD exports in this folder carry geometry only, so KiCad's 3D viewer paints
them in its default beige-grey.  On a panel that reads wrong: a bank of black
switches, charcoal sliders and a dark thumbstick should look like what they
are.  A footprint's 3D model has no colour of its own, so the colour has to live
in the file: this appends a `STYLED_ITEM` / `FILL_AREA_STYLE` presentation to
each body (OpenCASCADE and KiCad's own STEP reader both honour it).

The files keep their geometry byte for byte; only entities are added, so the
board's model references and its placement digest do not change.

    python3 hw/3dshapes/tint.py           # tint (or re-tint) the local bodies
"""

from __future__ import annotations

import re
from pathlib import Path

HERE = Path(__file__).resolve().parent

# file -> (r, g, b).  Slightly desaturated values, so the panel reads as
# hardware rather than as a toy.
COLOURS: dict[str, tuple[int, int, int]] = {
    "bourns_pta2043.step": (58, 60, 64),  # slider body: charcoal
    "cherry_mx_1u.step": (44, 44, 46),  # switch housing: near-black
    "adafruit_512_joystick.step": (70, 72, 76),  # thumbstick: mid charcoal
    "ck_os103012.step": (36, 36, 38),  # mode selectors: black
    "ssd1306_096_i2c_4p.step": (32, 36, 42),  # display module: slate
}

BREP = re.compile(
    r"#(\d+) = (?:ADVANCED_BREP_SHAPE_REPRESENTATION|"
    r"MANIFOLD_SURFACE_SHAPE_REPRESENTATION)\('([^']*)',\(([^)]*)\),#(\d+)\);",
    re.DOTALL,
)
DEFINITION = re.compile(r"^#(\d+) = ([A-Z_0-9]+)", re.MULTILINE)


def tint(path: Path, colour: tuple[int, int, int]) -> int:
    """Add a presentation style to every brep in `path`; return how many."""
    text = path.read_text()
    definitions = {int(number): kind for number, kind in DEFINITION.findall(text)}
    next_id = max(definitions) + 1
    lines: list[str] = []
    styled = 0
    for match in BREP.finditer(text):
        items = [int(item) for item in re.findall(r"#(\d+)", match.group(3))]
        context = match.group(4)
        solids = [item for item in items
                  if definitions.get(item) != "AXIS2_PLACEMENT_3D"]
        if not solids:
            continue
        r, g, b = (channel / 255 for channel in colour)
        shade = f"#{next_id}"
        lines.append(f"{shade} = COLOUR_RGB('',{r:.4f},{g:.4f},{b:.4f});")
        next_id += 1
        fill = f"#{next_id}"
        lines.append(f"{fill} = FILL_AREA_STYLE_COLOUR('',{shade});")
        next_id += 1
        area = f"#{next_id}"
        lines.append(f"{area} = FILL_AREA_STYLE('',({fill}));")
        next_id += 1
        surface = f"#{next_id}"
        lines.append(f"{surface} = SURFACE_STYLE_FILL_AREA({area});")
        next_id += 1
        side = f"#{next_id}"
        lines.append(f"{side} = SURFACE_SIDE_STYLE('',({surface}));")
        next_id += 1
        usage = f"#{next_id}"
        lines.append(f"{usage} = SURFACE_STYLE_USAGE(.BOTH.,{side});")
        next_id += 1
        style = f"#{next_id}"
        lines.append(f"{style} = PRESENTATION_STYLE_ASSIGNMENT(({usage}));")
        next_id += 1
        named = []
        for solid in solids:
            lines.append(f"#{next_id} = STYLED_ITEM('',({style}),#{solid});")
            named.append(f"#{next_id}")
            next_id += 1
        lines.append(
            "MECHANICAL_DESIGN_GEOMETRIC_PRESENTATION_REPRESENTATION"
        )
        lines[-1] = (f"#{next_id} = MECHANICAL_DESIGN_GEOMETRIC_PRESENTATION"
                     f"_REPRESENTATION('',({','.join(named)}),#{context});")
        next_id += 1
        styled += len(solids)
    if not styled:
        return 0
    end = text.rindex("ENDSEC;")
    text = text[:end] + "\n".join(lines) + "\n" + text[end:]
    path.write_text(text)
    return styled


def main() -> int:
    total = 0
    for name, colour in COLOURS.items():
        path = HERE / name
        if not path.exists():
            print(f"missing {name}")
            continue
        solids = tint(path, colour)
        print(f"{name}: {solids} solid(s) tinted {colour}")
        total += solids
    return 0 if total else 1


if __name__ == "__main__":
    raise SystemExit(main())
