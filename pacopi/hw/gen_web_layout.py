#!/usr/bin/env python3
"""Export the panel PCB's placement as the web panel's layout.

The simulator page (`src/sim/page.html`) is an ergonomics testbed for the
physical board, so it must place every control exactly where the PCB places it,
at the PCB's physical size.  This script rebuilds the board with `gen_pcb.py`
and emits `src/sim/board_layout.json`, which the simulator
serves at `/board`.

    python3 hw/gen_web_layout.py            # write src/sim/board_layout.json
    cargo sim                              # http://127.0.0.1:8080

Coordinates are millimetres, origin at the board's top-left, y towards the
player (the same convention as `gen_pcb.py` and KiCad).  Courtyard bounding
boxes give the size of each part; the page draws the actual control (slider
body, 1u keycap, 3 mm LED, ...) inside that footprint.

Requires KiCad's Python bindings (`pcbnew`), and imports `gen_pcb.py` to get the
section frames (which live only in the generator, not the board file).
"""

from __future__ import annotations

import json
import re
import sys
from importlib import import_module
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
BOARD = HERE / "kicad" / "pacopi.kicad_pcb"
OUT = ROOT / "src" / "sim" / "board_layout.json"

sys.path.insert(0, str(HERE))
gen_pcb = import_module("gen_pcb")
silkscreen = import_module("silkscreen")

# The firmware's ParamId order.  `src/params.rs` is the source of truth; parse it
# so a new parameter cannot silently shift the slider-to-pot mapping.
PARAMS_RS = ROOT / "src" / "params.rs"


def firmware_params() -> list[tuple[str, str, str, str]]:
    text = PARAMS_RS.read_text()
    block = text[text.index("params! {"):]
    found = re.findall(
        r'^\s*(\w+)\s*=\s*"([^"]+)",\s*"([^"]+)",\s*(\w+),', block, re.MULTILINE
    )
    if len(found) != 30:
        raise SystemExit(f"expected 30 params in params.rs, found {len(found)}")
    return [(variant, name, label, group.lower())
            for variant, name, label, group in found]


def box(lay, ref: str) -> tuple[float, float, float, float]:
    """Courtyard bbox (x, y, w, h) for a placed footprint."""
    x0, y0, x1, y1 = lay.box(ref)
    return (x0, y0, x1 - x0, y1 - y0)


def centre(lay, ref: str) -> tuple[float, float, float, float]:
    x, y, w, h = box(lay, ref)
    return (x + w / 2, y + h / 2, w, h)


def r(value: float) -> float:
    return round(value, 3)


def main() -> int:
    lay = gen_pcb.build()

    params = firmware_params()
    slider_labels = silkscreen.SLIDERS
    channel_refs = silkscreen.CHANNEL_REFS
    if len(slider_labels) != 32 or len(channel_refs) != 32:
        raise SystemExit(f"expected 32 channels, found {len(channel_refs)}")

    pots = []
    for index, (variant, name, _label, group) in enumerate(params):
        ref = channel_refs[index]
        cx, cy, w, h = centre(lay, ref)
        pots.append({
            "ref": ref,
            "param": variant,
            "kind": "switch" if ref.startswith("SW") else "pot",
            "name": name,
            "label": slider_labels[index],
            "group": group,
            "cx": r(cx),
            "cy": r(cy),
            "w": r(w),
            "h": r(h),
            "ly": r(cy + h / 2 + 3.0),
        })
    for ref, name, label in (("RV31", "master", "MASTER VOL"),
                             ("RV32", "bpm", "BPM")):
        cx, cy, w, h = centre(lay, ref)
        pots.append({
            "ref": ref,
            "param": name,
            "kind": "pot",
            "name": name,
            "label": label,
            "group": "performance",
            "cx": r(cx),
            "cy": r(cy),
            "w": r(w),
            "h": r(h),
            "ly": r(cy + h / 2 + 3.0),
        })

    keys = []
    for index, name in enumerate(silkscreen.KEYS):
        ref = f"SW{index + 1}"
        cx, cy, _w, _h = centre(lay, ref)
        black = "#" in name
        keys.append({
            "ref": ref,
            "name": f"key{index}",
            "label": name,
            "midi": 41 + index,
            "black": black,
            "cx": r(cx),
            "cy": r(cy),
            "w": r(gen_pcb.BLACK_CAP_W if black else gen_pcb.KEYCAP_W),
            "d": r(gen_pcb.BLACK_CAP_D if black else gen_pcb.WHITE_CAP_D),
        })

    steps = []
    for index in range(16):
        sw = f"SW{33 + index}"
        led = f"LED{index + 1}"
        cx, cy, _w, _h = centre(lay, sw)
        lx, ly, _lw, _lh = centre(lay, led)
        tx, ty = lay.labels[sw]
        steps.append({
            "i": index,
            "ref": sw,
            "led": led,
            "label": f"STEP {index + 1}",
            "cx": r(cx),
            "cy": r(cy),
            "w": 18.0,
            "h": 18.0,
            "lx": r(lx),
            "ly": r(ly),
            "tx": r(tx),
            "ty": r(ty),
        })

    transport_spec = [
        ("SW49", "save", "SAVE"),
        ("SW50", "load", "LOAD"),
        ("SW51", "play", "PLAY"),
        ("SW52", "arp", "ARP"),
        ("SW53", "hold", "HOLD"),
        ("SW54", "transpose", "TRANSPOSE"),
        ("SW55", "seq-clear", "CLEAR"),
    ]
    transport = []
    for ref, name, label in transport_spec:
        cx, cy, _w, _h = centre(lay, ref)
        _x, _y, _bw, _bh = box(lay, ref)
        transport.append({
            "ref": ref,
            "name": name,
            "label": label,
            "cx": r(cx),
            "cy": r(cy),
            "w": 18.0,
            "h": 18.0,
            "ly": r(lay.labels[ref][1]),
        })

    status = []
    for ref, label in zip(silkscreen.STATUS_LED_REFS, silkscreen.STATUS_LEDS,
                          strict=True):
        led_ref = f"LED{ref}"
        cx, cy, _w, h = centre(lay, led_ref)
        status.append({
            "ref": led_ref,
            "label": label,
            "cx": r(cx),
            "cy": r(cy),
            "d": 3.0,
            "ly": r(cy + h / 2 + 2.8),
            "showLabel": False,
        })

    ox, oy, ow, oh = centre(lay, "SW66")
    octave = {"ref": "SW66", "cx": r(ox), "cy": r(oy), "w": r(ow), "h": r(oh),
              "ly": r(oy + oh / 2 + 2.9), "label": lay.labels.get("SW66")}

    # The thumbstick is soldered flat on the board; its courtyard is the body,
    # and the stick itself pokes up through the panel's 14 mm hole.
    bx, by, bw, bh = centre(lay, "J3")
    bender = {"ref": "J3", "cx": r(bx), "cy": r(by), "w": r(bw), "h": r(bh),
              "d": 14.0, "ly": r(by + bh / 2 + 2.9)}

    pw, py, pww, phh = centre(lay, "SW65")
    power = {"ref": "SW65", "cx": r(pw), "cy": r(py), "w": r(pww), "h": r(phh),
             "ly": r(lay.labels["SW65"][1]), "rot": 90}

    jx, jy, jw, jh = centre(lay, "J1")
    jack = {"ref": "J1", "cx": r(jx), "cy": r(jy), "w": r(jw), "h": r(jh),
            "ly": r(lay.labels["J1"][1]),
            "label": silkscreen.JACK_LABEL}

    ux, uy, uw, uh = centre(lay, "U8")
    pico = {"ref": "U8", "cx": r(ux), "cy": r(uy), "w": r(uw), "h": r(uh)}

    dx, dy, dw, dh = centre(lay, "DS1")
    display = {"ref": "DS1", "label": "DISPLAY",
               "cx": r(dx), "cy": r(dy), "w": r(dw), "h": r(dh)}

    frames = []
    for title, x0, y0, x1, y1, ty in lay.frames:
        frames.append({
            "t": title,
            "x": r(x0), "y": r(y0),
            "w": r(x1 - x0), "h": r(y1 - y0),
            "tx": r(x0 + gen_pcb.FRAME_PAD if title else (x0 + x1) / 2),
            "ty": r(ty),
            "a": "l" if title else "c",
        })

    main = set()
    main.update(f"RV{i}" for i in range(1, 33))
    main.update(f"SW{i}" for i in range(1, 67))
    main.update(f"SW{i}" for i in range(67, 73))
    main.update(f"LED{i}" for i in list(range(1, 17)) + list(range(27, 31)))
    main.update({"J1", "J3", "U8", "DS1"})

    ghost = []
    for ref, part in gen_pcb.PARTS.items():
        if ref in main or part.kind == "foot":
            continue
        cx, cy, w, h = centre(lay, ref)
        ghost.append({
            "ref": ref,
            "value": silkscreen.function_label(ref, part.value),
            "cx": r(cx), "cy": r(cy), "w": r(w), "h": r(h),
            "side": "F",
        })

    holes = []

    silks = [{"t": t, "x": r(x), "y": r(y), "size": r(size), "bold": bold,
              "a": "l" if align else "c", "angle": r(angle)}
             for t, x, y, size, bold, align, angle in lay.silks]

    # The board's own marks: the name-and-tilde logo, the seven adhesive feet
    # on the back, and the bender's direction arrows.
    feet = []
    for ref in gen_pcb.PARTS:
        if gen_pcb.PARTS[ref].kind != "foot":
            continue
        hx, hy, _hw, _hh = centre(lay, ref)
        feet.append({"ref": ref, "cx": r(hx), "cy": r(hy), "d": 10.0})
    logo = {"cx": r(lay.logo[0]), "cy": r(lay.logo[1]), "d": r(2 * lay.logo[2]),
            "text": "~"}
    checker = {"x0": r(lay.checker[0]), "y0": r(lay.checker[1]),
               "x1": r(lay.checker[2]), "y1": r(lay.checker[3]),
               "cell": r(lay.checker[4])}
    arrows = [{"x0": r(x0), "y0": r(y0), "x1": r(x1), "y1": r(y1)}
              for x0, y0, x1, y1 in lay.arrows]

    data = {
        "board": {"w": gen_pcb.BOARD_W, "h": gen_pcb.BOARD_H, "r": gen_pcb.CORNER_R},
        "frames": frames,
        "pots": pots,
        "keys": keys,
        "steps": steps,
        "transport": transport,
        "status": status,
        "octave": octave,
        "bender": bender,
        "power": power,
        "jack": jack,
        "pico": pico,
        "display": display,
        "holes": holes,
        "ghost": ghost,
        "silks": silks,
        "feet": feet,
        "logo": logo,
        "checker": checker,
        "arrows": arrows,
        "scale": {
            "key_pitch": 19.05,
            "slider_pitch": 13.8,
            "led_pitch": 8.89,
            "key_depth_white": gen_pcb.WHITE_CAP_D,
            "key_depth_black": gen_pcb.BLACK_CAP_D,
        },
    }

    OUT.write_text(json.dumps(data, separators=(",", ":"), sort_keys=False) + "\n")
    print(f"wrote {OUT.relative_to(ROOT)}  "
          f"({len(pots)} pots, {len(keys)} keys, {len(steps)} steps, "
          f"{len(transport)} transport, {len(status)} status, "
          f"{len(ghost)} hidden parts, {len(frames)} frames)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
