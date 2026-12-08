#!/usr/bin/env python3
"""Generate deterministic PCB placement, connectivity, outline and silkscreen.

Every part sits on the front, because the panel is the board: the parts a
player touches and the support parts they never see are both soldered from the
back, so the back stays a bare routing layer.

The layout follows the SH-101's two rows of modules, rear to front:

```text
  top    row A starts at the board edge; no separate rear band
  row A  VCO | SOURCE MIXER | VCF | ENV / VCA
         ----- one justified row of resistors in the gap
  row B  CONTROLLER | MASTER | LFO | TRANSPORT | pacopi: Pico 2 + farm
  lower  BENDER / OCTAVE | 16 STEP buttons, each under its own step LED
  keys   19 white keys on 19.05 mm centres, 13 1u black keys flush at the back
```

    python3 hw/gen_pcb.py
    python3 hw/gen_pcb.py --check
    python3 hw/route.py --passes 20
    python3 hw/audit.py
    kicad-cli pcb drc --severity-all -o hw/kicad/pcb-drc.rpt \\
        hw/kicad/pacopi.kicad_pcb          # 0 violations, 0 unconnected
    kicad-cli pcb export svg --layers F.Silkscreen,Edge.Cuts \\
        -o panel.svg hw/kicad/pacopi.kicad_pcb
    python3 hw/gen_sch.py                  # the schematic, from this board

Requires KiCad's Python bindings (`pcbnew`) and the KiCad footprint library.
"""

from __future__ import annotations

import hashlib
import math
import sys
from dataclasses import dataclass
from importlib import import_module
from itertools import pairwise
from pathlib import Path

try:
    import pcbnew
except ImportError:  # Debian/Ubuntu KiCad bindings
    sys.path.append("/usr/lib/python3/dist-packages")
    import pcbnew  # type: ignore[import-not-found]

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
netlist = import_module("netlist")
silkscreen = import_module("silkscreen")

OUT = HERE / "kicad" / "pacopi.kicad_pcb"
FOOTPRINTS = Path("/usr/share/kicad/footprints")
LOCAL_FOOTPRINTS = HERE / "kicad" / "pacopi.pretty"
LOCAL_LIBS = {
    "pacopi": LOCAL_FOOTPRINTS,
    "SSD1306": HERE / "kicad" / "SSD1306.pretty",
}

# ---------------------------------------------------------------------------
# The panel is built from horizontal bands, top (rear) to bottom (front).  Each
# band is sized from the parts it holds, so no box can keep dead space: the
# plan below is filled in once the footprints can be measured.
# ---------------------------------------------------------------------------

CORNER_R = 6.0
EDGE = 0.5  # frames stay this far inside the board edge, so the silk prints

POT_PITCH = 13.8  # the PTA2043 is 11.1 mm wide; the SH-101 is airier
POT_WIDTH = 10.08  # its courtyard across the slider body
# The MX footprint's outer box (Dwgs.User) is its 1u cell, 19.05 mm square.
KEY_BOX_W = 19.05
KEY_PITCH = KEY_BOX_W  # keys sit on their 1u cells, with no gap
KEYCAP_W = 18.4  # a 1u keycap across the flats
BLACK_CAP_W = 13.0  # a black keycap is narrow enough to clear its neighbours
BLACK_CAP_D = 19.05  # 1u deep; its front edge meets the white keycaps
WHITE_CAP_D = 28.575  # 1.5u deep
SW_COURT_W = 13.29  # MX switch courtyard across the keycap
MX_ORIGIN_X = 2.54  # pad 1 sits this far left of the switch/keycap centre
DIODE_PITCH = 10.2  # a DO-35 body plus a hair
FRAME_PAD = 3.0  # section frame to the nearest part, on every side

# The panel is exactly 19 key cells wide, so the keyboard runs edge to edge.
BOARD_W = 19 * KEY_BOX_W

# Band arithmetic, in millimetres.  `TITLE_BAND` is the strip at the top of a
# frame that holds its title; `BOTTOM_PAD` is the plain margin under the last
# part.  Together they are the whole slack in a box.
TITLE_BAND = 4.0
BOTTOM_PAD = 1.5
LABEL_DY = 3.0  # part courtyard bottom to its legend centre
LABEL_H = 1.1  # legend text height
LEGEND_H = LABEL_H / 2
RES_GAP = 1.2  # resistor courtyard to either band
KEY_GAP = 1.5  # lower band to the key diode row
DIODE_TO_KEY = 2.0  # key diode row to the black keycap's back edge
KEY_FRONT_MARGIN = 3.75  # white keycap front to the board's front edge

# The transport block is the tallest thing in row B, so its gaps are
# arithmetic rather than taste: a keycap, its legend, the next keycap, the lamp
# under it and the legend under that, each with the smallest gap that prints.
TRANSPORT_LABEL_GAP = 1.7  # keycap front edge to legend centre
TRANSPORT_ROW_GAP = KEYCAP_W + TRANSPORT_LABEL_GAP + LEGEND_H + 0.8
LAMP_R = 1.5  # a 3 mm status lamp's body radius
LAMP_GAP = 0.5  # keycap front edge to the lamp courtyard
LAMP_LABEL_GAP = 1.1  # lamp courtyard to its legend centre

ROW_X = 12.0  # row A's left margin


def mm(value: float) -> int:
    """Millimetres to KiCad's nanometres."""
    return round(value * 1_000_000)


def vec(x: float, y: float) -> pcbnew.VECTOR2I:
    return pcbnew.VECTOR2I(mm(x), mm(y))


# ---------------------------------------------------------------------------
# Parts: what each reference is, which side it is on, and how it is labelled.
# ---------------------------------------------------------------------------

POT = "Potentiometer_THT:Potentiometer_Bourns_PTA2043_Single_Slide"
MX = "Button_Switch_Keyboard:SW_Cherry_MX_1.00u_PCB"
LED3 = "LED_THT:LED_D3.0mm"
DIODE = "Diode_THT:D_DO-35_SOD27_P7.62mm_Horizontal"
RES = "Resistor_THT:R_Axial_DIN0207_L6.3mm_D2.5mm_P10.16mm_Horizontal"
DISC = "Capacitor_THT:C_Disc_D5.0mm_W2.5mm_P5.00mm"
ELEC = "Capacitor_THT:CP_Radial_D6.3mm_P2.50mm"
PICO = "Module:RaspberryPi_Pico_Common_THT"
TSSOP28 = "Package_SO:TSSOP-28_4.4x9.7mm_P0.65mm"
SSOP24 = "Package_SO:SSOP-24_5.3x8.2mm_P0.65mm"
DIP8 = "Package_DIP:DIP-8_W7.62mm"
DIP16 = "Package_DIP:DIP-16_W7.62mm"
SOT23 = "Package_TO_SOT_SMD:SOT-23"
SOT235 = "Package_TO_SOT_SMD:SOT-23-5_HandSoldering"
SOT236 = "Package_TO_SOT_SMD:SOT-23-6"
RES_SMD = "Resistor_SMD:R_0603_1608Metric"
CAP_SMD = "Capacitor_SMD:C_0603_1608Metric"
SYNC_JACK = "Connector_Audio:Jack_3.5mm_PJ320D_Horizontal"
TO92 = "Package_TO_SOT_THT:TO-92_Inline"
# The bender is the bare PS2-style thumbstick, soldered flat on the board;
# the local footprint carries its two pot rails, both wipers and the push
# switch (pads 1 V+, 2 V, 3 V-, 4 H+, 5 H, 6 H-, 7 SEL+, 8 SEL-).
JOYSTICK = "pacopi:Joystick_PS2_Thumb"
# A full-size panel toggle with PC pins: the only lever on the board, and the
# only switch a player flips rather than presses.
POWER_SW = "pacopi:Toggle_DPDT_PC"
OCTAVE_SW = "Button_Switch_THT:SW_Slide_SP3T_Straight_CK_OS103012MU1QP1"
# The six discrete mode selectors are the same C&K SP3T as the octave switch,
# rotated 90 degrees so the long body lies front-to-back in the slider slots.

FRONT = pcbnew.F_Cu  # every part: the panel is the front, the back is copper


@dataclass(frozen=True)
class Part:
    """One footprint on the board.

    `kind` only decides how the panel label is drawn: `pot` gets its function
    label, `switch`, `step` and `display` get theirs, `key` keeps its note
    name on the fab layer, `led` and `mount` get nothing.
    """

    footprint: str
    value: str
    kind: str = "other"


PARTS: dict[str, Part] = {}


def add(refs, footprint, value, kind="other"):
    for ref in refs:
        if ref in PARTS:
            raise SystemExit(f"{ref} added twice")
        PARTS[ref] = Part(footprint, value, kind)


# Keep reference numbers stable where discrete inputs use selectors instead.
REMOVED_POTS = {4, 9, 17, 22, 24, 28}
add([f"RV{i}" for i in range(1, 33) if i not in REMOVED_POTS], POT,
    "10k LIN", "pot")
add(["SW67", "SW68", "SW69", "SW70", "SW71", "SW72"], OCTAVE_SW, "SP3T",
    "pot")
add([f"SW{i}" for i in range(1, 33)], MX, "MX2A", "key")  # keybed
add([f"SW{i}" for i in range(33, 49)], MX, "MX2A", "step")  # sequencer
add([f"SW{i}" for i in range(49, 56)], MX, "MX2A", "switch")  # transport
add(["SW65"], POWER_SW, "DPDT 2-POS", "switch")
add(["SW66"], OCTAVE_SW, "SP3T", "header")
add([f"LED{i}" for i in list(range(1, 17)) + list(range(27, 31))], LED3,
    "YELLOW 3MM DIFFUSED", "led")
add([f"D{i}" for i in range(1, 58)], DIODE, "1N4148")

add(["U8"], "pacopi:Pico2_NoSilk", "Raspberry Pi Pico 2")
add(["U1", "U2"], TSSOP28, "TLC59116")
add(["U6", "U7", "U12"], SSOP24, "CD74HC4067")
add(["U9"], SOT235, "74LVC1G04")
add(["U13"], SOT236, "74LVC2G17")
add(["Q1"], SOT23, "AO3401A")
add(["U3"], DIP16, "74HC138")
add(["U4"], DIP8, "MCP4921")
add(["U5"], DIP8, "MCP6002")
add(["U11"], DIP8, "LM386N-1")
add(["U10"], TO92, "MCP1700-3302E/TO")
JACK = "pacopi:Jack_3.5mm_CUI_SJ1-3525N_Horizontal_NoSilk"
add(["J1"], JACK, "AUDIO OUT", "switch")
add(["J3"], JOYSTICK, "BENDER", "header")
add(["J4"], SYNC_JACK, "SYNC IN", "other")
add(["DS1"], "SSD1306:128x64OLED", "SSD1306", "display")
# Seven adhesive feet on the bare back: no copper, no holes, so they are
# placed in the flat gaps between the through-hole pads.
add([f"H{i}" for i in range(1, 8)], "pacopi:Foot_Adhesive_D10", "FOOT D10",
    "foot")

add(["R3", "R4"], RES, "4.7k")
add(["R5", "R6"], RES, "3.3k")
add(["R7", "R8", "R9", "R10", "R11", "R14"], RES, "10k")
add(["R33", "R34"], RES, "10k")  # selector middle-rail divider
add(["R1", "R2", "R12", "R13", "R18", "R19", "R20", "R21"], RES, "10k")
add(["R15"], RES, "510R")
add(["R16"], RES, "10R")
add(["R17"], RES, "100k")
add(["R37"], RES, "100k")  # bender-push pull-up at mux C
add(["R38", "R39"], RES_SMD, "1k")  # sync input series
add(["R40", "R41"], RES_SMD, "100k")  # sync input pull-downs
add(["R35", "R36"], RES, "22R")  # jack series resistors, tip and ring

add(["C35", "C36", "C37"], CAP_SMD, "100nF")  # sync filtering/decoupling
add(["C1", "C25", "C26"], DISC, "1uF")
add(["C2", "C3"], DISC, "1nF")
add(["C23", "C24", "C29"], DISC, "100pF")  # one mux settling cap per ADC bank
add(["C11", "C12", "C13", "C14", "C15", "C16", "C17", "C18", "C19", "C20",
     "C21", "C22", "C27", "C28", "C31", "C33", "C34"], DISC, "100nF")
add(["C4", "C5", "C6", "C8", "C10", "C32"], ELEC, "10uF")
add(["C7", "C9"], ELEC, "100uF")
add(["C30"], ELEC, "220uF")


# A few parts use the maker's own STEP body rather than the generic library
# model, and every Cherry MX switch carries the keycap its key actually wears.
# Paths are relative to KIPRJMOD (hw/kicad).
#
# The local bodies are authored in KiCad's model frame: X and Y are the
# footprint's pad-1 axes with Y pointing *up* (the STEP convention), and Z is
# up from the board.  `hw/3dshapes/README.md` records the per-part frames; the
# keycaps and the toggle body are generated by `hw/3dshapes/make_bodies.py`.
# A body drawn in footprint coordinates (Y down) lands mirrored about the
# footprint origin, so keep the local STEP files in the model frame and leave
# the offsets at zero.
MODELS: dict[str, tuple[tuple[str, tuple[float, float, float]], ...]] = {
    # 4-pin I2C SSD1306 module: the footprint is local, the body is local too.
    "DS1": (("../3dshapes/ssd1306_096_i2c_4p.step", (0.0, 0.0, 0.0)),),
    # The thumbstick body, drawn in the stick's own axis (the footprint origin).
    "J3": (("../3dshapes/adafruit_512_joystick.step", (0.0, 0.0, 0.0)),),
    # The panel toggle's body, in the footprint's bushing frame.
    "SW65": (("../3dshapes/toggle_dpdt.step", (0.0, 0.0, 0.0)),),
}
for _ref in ("SW66", "SW67", "SW68", "SW69", "SW70", "SW71", "SW72"):
    MODELS[_ref] = (("../3dshapes/ck_os103012.step", (0.0, 0.0, 0.0)),)
# The keys are coloured by what they are: white 1.5u caps on the white keys,
# black 1u caps on the black ones, and grey 1u caps on the step and transport
# buttons.  The colour lives in the STEP body, so each kind is its own file.
for _index, _name in enumerate(silkscreen.KEYS, start=1):
    _cap = ("../3dshapes/keycap_1u_black.step" if "#" in _name
            else "../3dshapes/keycap_1_5u_white.step")
    MODELS[f"SW{_index}"] = (("../3dshapes/cherry_mx_1u.step", (0.0, 0.0, 0.0)),
                             (_cap, (0.0, 0.0, 0.0)))
for _index in range(33, 56):
    MODELS[f"SW{_index}"] = (("../3dshapes/cherry_mx_1u.step", (0.0, 0.0, 0.0)),
                             ("../3dshapes/keycap_1u_grey.step", (0.0, 0.0, 0.0)))
for _ref in PARTS:
    if _ref.startswith("RV"):
        MODELS[_ref] = (("../3dshapes/bourns_pta2043.step", (0.0, 0.0, 0.0)),)


# ---------------------------------------------------------------------------
# The board being drawn: it owns the footprints, where they went, and the
# section frames the silkscreen is ruled with.
# ---------------------------------------------------------------------------


class Layout:
    def __init__(self, board):
        self.board = board
        self.fps: dict[str, pcbnew.FOOTPRINT] = {}
        self.pos: dict[str, tuple[float, float, float]] = {}
        self.frames: list[tuple[str, float, float, float, float, float]] = []
        self.labels: dict[str, tuple[float, float]] = {}  # ref -> function label
        self.silks: list[tuple[str, float, float, float, bool, int, float]] = []
        self.farm = (0.0, 0.0, 0.0, 0.0)  # the support-part box
        self.sequencer_centre = 0.0  # x of the step row, for the diode row
        self.stick_box = (0.0, 0.0, 0.0, 0.0)  # the bender's courtyard
        self.switch_cx = 0.0  # the octave switch's centre
        self.bender = (0.0, 0.0, 0.0)  # bender box: x0, x1 and the mid line
        self.transport_box = (0.0, 0.0)  # transport frame, for the board mark
        self.logo = (0.0, 0.0, 0.0)  # the board mark: x, y, radius
        self.scale_label = (0.0, 0.0)  # the octave scale's centre
        self.arrows: list[tuple[float, float, float, float]] = []  # silk arrows
        self.checker = (0.0, 0.0, 0.0, 0.0, 0.0)  # the checkerboard rule
        # Sections are recorded here and ruled once every part is placed, so a
        # frame's title can sit above whatever actually ended up in it.
        self.sections: list[
            tuple[str, float, float, tuple[float, float], tuple, float | None,
                  float | None]
        ] = []

    # -- parts --------------------------------------------------------------
    def footprint(self, ref: str) -> pcbnew.FOOTPRINT:
        if ref in self.fps:
            return self.fps[ref]
        part = PARTS[ref]
        lib, item = part.footprint.split(":", 1)
        if lib in LOCAL_LIBS:
            fp = pcbnew.FootprintLoad(str(LOCAL_LIBS[lib]), item)
        else:
            fp = pcbnew.FootprintLoad(str(FOOTPRINTS / f"{lib}.pretty"), item)
            if fp is None:
                fp = pcbnew.FootprintLoad(str(LOCAL_FOOTPRINTS), item)
        if fp is None:
            raise SystemExit(f"footprint not found: {part.footprint}")
        # An edge-mount part (the audio jack) draws the board edge it wants
        # in its own footprint; that would cut the outline we are drawing.
        for graphic in list(fp.GraphicalItems()):
            if graphic.GetLayer() == pcbnew.Edge_Cuts:
                fp.Remove(graphic)
            elif ref == "J1" and graphic.GetLayer() == pcbnew.F_SilkS:
                # These edge-overhanging parts would trip the silk-to-edge
                # check; their outlines/labels are drawn by the board.
                fp.Remove(graphic)
        self.board.Add(fp)
        fp.SetReference(ref)
        if ref in MODELS:
            fp.Models().clear()
            for model, (ox, oy, oz) in MODELS[ref]:
                m = pcbnew.FP_3DMODEL()
                m.m_Filename = f"${{KIPRJMOD}}/{model}"
                m.m_Show = True
                m.m_Offset = pcbnew.VECTOR3D(ox, oy, oz)
                m.m_Rotation = pcbnew.VECTOR3D(0.0, 0.0, 0.0)
                m.m_Scale = pcbnew.VECTOR3D(1.0, 1.0, 1.0)
                fp.Add3DModel(m)
        # The Value is what the panel prints, and what `gen_sch.py` turns into
        # the schematic's Value: the control's function for panel parts, the
        # electrical value for everything else.
        fp.SetValue(silkscreen.function_label(ref, part.value))
        fields = (fp.Reference(), fp.Value())
        if part.kind == "foot":
            for field in fields:
                field.SetVisible(False)
            fields = ()
        for field in fields:
            field.SetLayer(pcbnew.F_Fab)
            field.SetVisible(True)
            # Fab text is read on the bench, so keep it upright whatever way
            # the part is turned.
            field.SetKeepUpright(True)
        self.fps[ref] = fp
        fp.SetPosition(vec(0.0, 0.0))
        return fp

    def box(self, ref: str) -> tuple[float, float, float, float]:
        """The courtyard bounding box of `ref` in board coordinates."""
        fp = self.fps[ref]
        fp.BuildCourtyardCaches()
        for layer in (pcbnew.F_CrtYd, pcbnew.B_CrtYd):
            poly = fp.GetCourtyard(layer)
            if poly.OutlineCount():
                box = poly.BBox()
                break
        else:  # no courtyard drawn: fall back to the pads
            box = fp.GetBoundingBox(False, False)
        return (box.GetX() / 1e6, box.GetY() / 1e6,
                (box.GetX() + box.GetWidth()) / 1e6,
                (box.GetY() + box.GetHeight()) / 1e6)

    def place(self, ref: str, x: float, y: float, rot: float = 0.0) -> str:
        if ref in self.pos:
            raise SystemExit(f"{ref} placed twice")
        fp = self.footprint(ref)
        fp.SetPosition(vec(x, y))
        fp.SetOrientationDegrees(rot)
        self.pos[ref] = (x, y, rot)
        return ref

    def place_centre(self, ref, cx, cy, rot=0.0) -> str:
        """Place `ref` so the centre of its courtyard lands on (cx, cy).

        The MX and PTA footprints put their origin on pad 1, not on the stem
        or the slider, so every panel part is placed by its courtyard: that is
        the point the panel cut-out and the keycap are centred on.
        """
        fp = self.footprint(ref)
        fp.SetPosition(vec(0.0, 0.0))
        fp.SetOrientationDegrees(rot)
        x0, y0, x1, y1 = self.box(ref)
        return self.place(ref, cx - (x0 + x1) / 2, cy - (y0 + y1) / 2, rot)

    def pack(self, refs, rect, rot=0.0, gap=1.5, row_gap=1.4) -> None:
        """Shelf-pack `refs` into `rect` without overlap or overflow.

        Parts keep their order, left to right then row by row, which is what
        makes a cluster readable on the board: decoupling next to its chip,
        the bias network next to the DAC, and so on.
        """
        x0, y0, x1, y1 = rect
        x, y, row = x0, y0, 0.0
        for ref in refs:
            fp = self.footprint(ref)
            fp.SetPosition(vec(0.0, 0.0))
            fp.SetOrientationDegrees(rot)
            bx0, by0, bx1, by1 = self.box(ref)
            width, height = bx1 - bx0, by1 - by0
            if x > x0 and x + width > x1:
                x, y, row = x0, y + row + row_gap, 0.0
            if x + width > x1 + 0.001 or y + height > y1 + 0.001:
                raise SystemExit(
                    f"no room for {ref} in {refs[0]}.. cluster, "
                    f"rect {rect} needs {(x + width - x0):.1f} mm wide")
            self.place(ref, x - bx0, y - by0, rot)
            x += width + gap
            row = max(row, height)

    def row(self, refs, x: float, y: float, gap: float = 1.0,
            rot: float = 0.0) -> float:
        """Place `refs` left to right with their courtyard tops on `y`.

        Returns the right edge of the last courtyard, so a caller can continue
        the row or stack another one under it.
        """
        for ref in refs:
            fp = self.footprint(ref)
            fp.SetPosition(vec(0.0, 0.0))
            fp.SetOrientationDegrees(rot)
            bx0, by0, bx1, _by1 = self.box(ref)
            self.place(ref, x - bx0, y - by0, rot)
            x += (bx1 - bx0) + gap
        return x - gap

    def column(self, refs, x: float, y: float, gap: float = 1.0,
               rot: float = 0.0) -> float:
        """Place `refs` top to bottom with their courtyard lefts on `x`."""
        for ref in refs:
            fp = self.footprint(ref)
            fp.SetPosition(vec(0.0, 0.0))
            fp.SetOrientationDegrees(rot)
            bx0, by0, _bx1, by1 = self.box(ref)
            self.place(ref, x - bx0, y - by0, rot)
            y += (by1 - by0) + gap
        return y - gap

    def section(self, title, x0, x1, band, refs=(), top=None,
                title_y=None) -> None:
        """Record a section frame; `render_frames` fixes the title position."""
        self.sections.append((title, x0, x1, band, refs, top, title_y))

    def render_frames(self) -> None:
        """Rule every section, its title left-aligned above its nearest part.

        The title sits halfway between the frame's top edge and the top of the
        highest courtyard, which gives the same padding above the text and
        between the text and the parts in every box the band height allows.
        The sequencer has no such room - its diode row fills the top strip - so
        it passes an explicit `title_y` in the free left corner.
        """
        for title, x0, x1, band, refs, top, title_y in self.sections:
            if title_y is None:
                if top is None:
                    top = min(self.box(ref)[1] for ref in refs)
                title_y = (band[0] + top) / 2
            self.frames.append((title, x0, band[0], x1, band[1], title_y))


def spread(widths, x0, x1) -> list[tuple[float, float]]:
    """Justify `widths` across `[x0, x1]`, the way a panel is ruled up."""
    if len(widths) == 1:
        return [(x0, widths[0])]
    gap = (x1 - x0 - sum(widths)) / (len(widths) - 1)
    if gap < 0:
        raise SystemExit(f"sections do not fit: {-gap:.1f} mm short")
    out, x = [], x0
    for width in widths:
        out.append((x, width))
        x += width + gap
    return out


# ---------------------------------------------------------------------------
# The band plan.  Every height below is measured from the footprints that fill
# it, so a box is always its contents, one title strip and one bottom margin:
# the board is as short as the parts allow, which is what it is bought by.
# ---------------------------------------------------------------------------

_COURTYARD: dict[tuple[str, float], tuple[float, float]] = {}


def courtyard(ref: str, rot: float = 0.0) -> tuple[float, float]:
    """The (width, height) of `ref`'s courtyard, measured once."""
    key = (ref, rot)
    if key not in _COURTYARD:
        scratch = Layout(pcbnew.CreateEmptyBoard())
        scratch.footprint(ref).SetOrientationDegrees(rot)
        x0, y0, x1, y1 = scratch.box(ref)
        _COURTYARD[key] = (x1 - x0, y1 - y0)
    return _COURTYARD[key]


POT_H = courtyard("RV1", 90.0)[1]  # 36.09
SLOT_SW_W = courtyard("SW67", 90.0)[0]  # the selector body, laid on its side
MX_H = courtyard("SW1")[1]  # 13.29
MX_TOP = 1.565  # MX courtyard above its pad-1 origin
DIODE_H = courtyard("D1")[1]  # 2.59
RES_H = courtyard("R1")[1]  # 3.09
STICK_H = courtyard("J3", 180.0)[1]  # 26.04
LAMP_H = courtyard("LED1")[1]  # 4.51
LOGO_BAND = 7.6  # the strip at the top of the farm that carries the title
TITLE_SIZE = 2.5  # clear the nearby audio pads as well as the farm title strip
JACK_CY = 43.0  # the audio jack's centre, down from the top of the farm

# Row A: a title strip, the sliders, their legends, one bottom margin.
VOICE = (EDGE, EDGE + TITLE_BAND + POT_H + LABEL_DY + LEGEND_H + BOTTOM_PAD)
VOICE_POT_CY = VOICE[0] + TITLE_BAND + POT_H / 2
VOICE_LABEL_Y = VOICE[0] + TITLE_BAND + POT_H + LABEL_DY

# One justified resistor row, centred in the gap between the two rows.
RES_Y = VOICE[1] + RES_GAP  # courtyard top
ROW_B_TOP = VOICE[1] + 2 * RES_GAP + RES_H

# Row B: the transport block (two key rows, the lamps under the caps, their
# legends) against the part farm.
TRANSPORT_CY = (ROW_B_TOP + TITLE_BAND + KEYCAP_W / 2,
                ROW_B_TOP + TITLE_BAND + KEYCAP_W / 2 + TRANSPORT_ROW_GAP)
LAMP_CY = TRANSPORT_CY[1] + KEYCAP_W / 2 + LAMP_GAP + LAMP_H / 2
BOTTOM_LEGEND_Y = LAMP_CY + LAMP_H / 2 + LAMP_LABEL_GAP
TRANSPORT_BOTTOM = BOTTOM_LEGEND_Y + LEGEND_H + BOTTOM_PAD
# The farm's deepest part is the audio jack, which is placed from its own edge
# rather than from the logo strip; everything else clears it.
FARM_H = JACK_CY + 6.30 + BOTTOM_PAD
RES_X1 = BOARD_W - 30.95  # the resistor row stops clear of the Pico 2
ROW_B = (ROW_B_TOP, ROW_B_TOP + max(FARM_H, TRANSPORT_BOTTOM - ROW_B_TOP))
# A row-B control is a slider (or selector) plus its legend; the pair is
# centred in the box, so the empty slack sits above and below it, not all at
# the bottom.
ROW_B_POT_CY = ((ROW_B[0] + ROW_B[1]) / 2
                - (LABEL_DY + LEGEND_H) / 2)
NEXT_OX_LABEL_Y = ROW_B[0] + TITLE_BAND + POT_H + LABEL_DY

# The lower band holds the bender and the sequencer; the taller of the two
# sets its height.
SEQ_CHAIN = DIODE_H + 1.0 + LAMP_H + 1.2 + LABEL_H + 2.8 + MX_H
LOWER_CONTENT = max(STICK_H, SEQ_CHAIN)
LOWER_H = TITLE_BAND + LOWER_CONTENT + BOTTOM_PAD
LOWER = (ROW_B[1], ROW_B[1] + LOWER_H)
SEQ_TOP = LOWER[0] + TITLE_BAND
STEP_DIODE_CY = SEQ_TOP + DIODE_H / 2
STEP_LED_CY = SEQ_TOP + DIODE_H + 1.0 + LAMP_H / 2
STEP_LABEL_Y = STEP_LED_CY + LAMP_H / 2 + 1.2 + LABEL_H / 2
STEP_Y = STEP_LABEL_Y + LABEL_H / 2 + 2.8 + MX_TOP

# The keybed: one diode row in front of the sequencer, then the black keys
# flush against the white ones, then the front margin.
KEY_DIODE_CY = LOWER[1] + KEY_GAP + DIODE_H / 2
BLACK_CAP_BACK = LOWER[1] + KEY_GAP + DIODE_H + DIODE_TO_KEY
WHITE_CAP_BACK = BLACK_CAP_BACK + BLACK_CAP_D
WHITE_Y = WHITE_CAP_BACK + WHITE_CAP_D / 2
BLACK_Y = WHITE_Y - WHITE_CAP_D / 2 - BLACK_CAP_D / 2
BOARD_H = WHITE_Y + WHITE_CAP_D / 2 + KEY_FRONT_MARGIN


# ---------------------------------------------------------------------------
# Row A: the voice modules, in panel order.  A part keeps its function
# wherever it sits: `hw/netlist.py` fixes what each ref controls, so moving a
# ref moves its pot and its label together, not the mux channel it drives.
# ---------------------------------------------------------------------------

VOICE_SPANS = [
    ("VCO", ["RV1", "RV2", "RV3", "RV5", "SW67"]),
    ("SOURCE MIXER", ["RV6", "RV7", "RV8", "RV10", "SW68"]),
    ("VCF", [f"RV{i}" for i in range(11, 17)]),
    ("ENV / VCA", ["SW69", "RV18", "RV19", "RV20", "RV21", "SW70"]),
]

# ---------------------------------------------------------------------------
# Row B: master, controller, LFO, the seven transport keys in two right-aligned
# rows with a status lamp centred under each of the lower four, then the farm.
# ---------------------------------------------------------------------------

TRANSPORT_REFS = [f"SW{i}" for i in range(49, 56)]
TRANSPORT_ROWS = (("SW49", "SW50", "SW55"), ("SW52", "SW53", "SW54", "SW51"))
TRANSPORT_LAMPS = (("LED28", "SW52"), ("LED29", "SW53"),
                   ("LED30", "SW54"), ("LED27", "SW51"))

ROW_B_CONTENTS = {
    "MASTER": ["RV31", "RV32"],
    "CONTROLLER": ["RV26", "RV29", "RV30", "RV27", "SW72"],
    "LFO": ["RV23", "RV25", "SW71"],
}

# The sixteen steps, in one row on the same pitch as the keyboard, each with
# its lamp above it: the pairs read as one control.
STEPS = [f"SW{i}" for i in range(33, 49)]
STEP_LEDS = [f"LED{i}" for i in range(1, 17)]
STEP_DIODES = [f"D{i}" for i in range(33, 58)]

# The keybed: 19 white keys at 19.05 mm and 13 black keys at the half pitch
# between them.  The black keycap fronts meet the 1.5u white-keycap boxes
# exactly flush.  The 3D printed white keycaps are 1.5u deep and
# notched at the back for the raised black keys.
WHITES = ["F2", "G2", "A2", "B2", "C3", "D3", "E3", "F3", "G3", "A3", "B3",
          "C4", "D4", "E4", "F4", "G4", "A4", "B4", "C5"]
BLACKS = {"F#2": "F2", "G#2": "G2", "A#2": "A2", "C#3": "C3", "D#3": "D3",
          "F#3": "F3", "G#3": "G3", "A#3": "A3", "C#4": "C4", "D#4": "D4",
          "F#4": "F4", "G#4": "G4", "A#4": "A4"}


def slot_width(count: int) -> float:
    """Frame width for `count` controls on the slider pitch."""
    return (count - 1) * POT_PITCH + POT_WIDTH + 2 * FRAME_PAD


def lay_voice(lay: Layout) -> None:
    """Row A: four voice modules, packed edge to edge from the left margin."""
    x = ROW_X
    for title, refs in VOICE_SPANS:
        first = x + FRAME_PAD + POT_WIDTH / 2
        for index, ref in enumerate(refs):
            # Selectors are round 3-position rotaries; pots are long sliders.
            lay.place_centre(ref, first + index * POT_PITCH, VOICE_POT_CY, 90.0)
        width = slot_width(len(refs))
        lay.section(title, x, x + width, VOICE, refs)
        x += width


def lay_control(lay: Layout) -> None:
    """Row B: master, controller, LFO, transport, and the part farm.

    The sections are packed edge to edge from the board's left edge, so row B
    is wider than row A and the Pico 2 gets the corner row A leaves free.  The
    transport keys are two right-aligned rows, so both rows share their right
    column, and each status lamp sits centred under its own keycap, between the
    cap and the legend.
    """
    x = EDGE
    for title in ("MASTER", "CONTROLLER", "LFO"):
        refs = ROW_B_CONTENTS[title]
        first = x + FRAME_PAD + POT_WIDTH / 2
        for index, ref in enumerate(refs):
            lay.place_centre(ref, first + index * POT_PITCH, ROW_B_POT_CY, 90.0)
        width = slot_width(len(refs))
        lay.section(title, x, x + width, ROW_B, refs,
                    top=ROW_B[0] + TITLE_BAND)
        x += width

    # Two rows: SAVE LOAD CLEAR over ARP HOLD TRANSPOSE PLAY.  The frame is
    # sized to a 1u keycap row, so the caps keep the same FRAME_PAD from the
    # frame as the sliders do.
    tx0 = x
    tx1 = tx0 + 3 * KEY_PITCH + KEYCAP_W + 2 * FRAME_PAD
    right = tx1 - FRAME_PAD - KEYCAP_W / 2  # cap centre of the right column
    for row, refs in enumerate(TRANSPORT_ROWS):
        for index, ref in enumerate(refs):
            columns = len(refs)
            lay.place(ref, right - (columns - 1 - index) * KEY_PITCH
                      + MX_ORIGIN_X, TRANSPORT_CY[row] - 5.08, 0.0)
    for ref in TRANSPORT_REFS:
        key_x0, _, key_x1, _ = lay.box(ref)
        top_row = ref in TRANSPORT_ROWS[0]
        y = (TRANSPORT_CY[0] + KEYCAP_W / 2 + TRANSPORT_LABEL_GAP if top_row
             else BOTTOM_LEGEND_Y)
        lay.labels[ref] = ((key_x0 + key_x1) / 2, y)
    # The lamps are centred under their own cap, in the strip between the cap
    # and the legend, so a key and its lamp read as one column.
    for led, key in TRANSPORT_LAMPS:
        key_x0, _, key_x1, _ = lay.box(key)
        lay.place_centre(led, (key_x0 + key_x1) / 2, LAMP_CY, 0.0)
    # Every row-B title sits on the same line: the transport's content top is
    # its keycap, not the switch courtyard, so it passes that explicitly.
    lay.section("TRANSPORT", tx0, tx1, ROW_B, TRANSPORT_REFS,
                top=ROW_B_TOP + TITLE_BAND)
    lay.transport_box = (tx0, tx1)
    lay.farm = (tx1, ROW_B[0], BOARD_W - EDGE, ROW_B[1])
    lay.section("", lay.farm[0], lay.farm[2], ROW_B, top=ROW_B[0])

    # Row A leaves the corner above this box free, so the Pico 2 hangs off the
    # top edge there and the display sits under its I2C pads.
    lay.place_centre("U8", BOARD_W - 18.84, 25.25, 0.0)


def lay_sync(lay: Layout) -> None:
    """Top-left clock/reset jack, Schmitt buffer and input network."""
    # The jack points out of the top edge; the small SMD parts sit below it,
    # inside the strip left of row A.
    lay.place_centre("J4", 6.2, 8.5, 90.0)
    lay.place_centre("U13", 6.0, 19.0, 0.0)
    for ref, x, y in (
        ("R38", 2.9, 17.5), ("R39", 9.1, 17.5),
        ("R40", 2.9, 21.0), ("R41", 9.1, 21.0),
        ("C36", 2.9, 24.5), ("C37", 9.1, 24.5),
        ("C35", 6.0, 22.8),
    ):
        lay.place_centre(ref, x, y, 90.0)


def lay_resistors(lay: Layout) -> None:
    """Place the panel-wide pull-ups and references between the control rows."""
    refs = [
        "R17", "R3", "R4", "R33", "R34", "R5", "R6",
        "R1", "R2", "R12", "R13", "R18", "R19", "R20", "R21",
    ]
    widths = []
    for ref in refs:
        fp = lay.footprint(ref)
        fp.SetPosition(vec(0.0, 0.0))
        fp.SetOrientationDegrees(0.0)
        bx0, _, bx1, _ = lay.box(ref)
        widths.append(bx1 - bx0)
    for ref, (x, _width) in zip(refs, spread(widths, ROW_X, RES_X1),
                                strict=True):
        _, by0, _, _ = lay.box(ref)
        lay.place(ref, x - lay.box(ref)[0], RES_Y - by0, 0.0)


def lay_farm(lay: Layout) -> None:
    """Every non-player part, in the box at the right of row B.

    The clusters follow the signal chains.  The three muxes and their enable
    logic sit at the left of the box, under the Pico's left pad row, where the
    select, enable and ADC nets come out; the audio chain runs left to right
    past its own caps, towards the jack; the power parts sit next to the
    display, with the step LED driver beside them.
    """
    x0, y0, _x1, _y1 = lay.farm
    fx, fy = x0 + 1.5, y0 + LOGO_BAND

    # Digital: the row decoder, the three muxes, then the status LED driver.
    # The muxes get a gap between them so their pad rows can escape sideways,
    # and their decoupling sits two pads clear of the right-hand row.
    lay.row(["U3"], fx, fy, rot=90.0)
    lay.row(["U2"], fx + 22.6, fy)  # status LED driver
    lay.row(["U6"], fx, fy + 11.6)  # bank A: the row-A voice pots
    lay.row(["U7"], fx, fy + 22.4)  # bank B: row B, ENV/VCA and the bender
    lay.row(["U12"], fx, fy + 33.2)  # bank C: master volume and BPM
    lay.row(["R37"], fx + 12.1, fy + 38.0)  # bender-push pull-up
    lay.row(["U9"], fx + 12.1, fy + 33.1)  # mux-enable inverter
    for index, ref in enumerate(["C11", "C13", "C15", "C17", "C23"]):
        lay.row([ref], fx + 12.1, fy + 11.6 + index * 4.2)
    for index, ref in enumerate(["C12", "C14", "C16", "C18", "C24", "C29"]):
        lay.row([ref], fx + 20.3, fy + 11.6 + index * 4.2)

    # Audio passives stay in this cluster: sending high-impedance filter and
    # bias nodes through the panel-wide resistor row makes them noise antennas.
    ax = fx + 35.1
    for index, ref in enumerate(["R14", "R15", "R16"]):
        lay.row([ref], ax + index * 12.5, fy - 7.4)
    # Bias and its divider get the shortest slots; the RC resistors can use
    # the remaining space without leaving the audio cluster.
    for index, ref in enumerate(["R7", "R10", "R11", "R8", "R9"]):
        lay.row([ref], ax + index * 12.5, fy - 4.0)
    lay.row(["U4"], ax, fy)  # MCP4921
    lay.row(["U5"], ax, fy + 13.0)  # MCP6002
    lay.row(["U11"], ax, fy + 26.0)  # LM386
    for index, ref in enumerate(["C1", "C2", "C3", "C19", "C20", "C21",
                                 "C31", "C33"]):
        lay.row([ref], ax + 12.0, fy + index * 4.2)
    for index, ref in enumerate(["C4", "C5", "C6", "C32", "C30"]):
        lay.row([ref], ax + 21.0, fy + index * 7.5)
    # The jack's series resistors stand on end beside C30, one per contact, so
    # a mono (TS) plug's ring-to-sleeve short lands on 22 R rather than on the
    # amplifier output. They are audio parts, not row parts.
    for index, ref in enumerate(["R35", "R36"]):
        lay.row([ref], ax + 29.0 + index * 4.0, fy + 28.0, rot=90.0)

    # Power: LDO, gate, their caps, then the step LED driver.
    px = fx + 75.1
    lay.row(["U10"], px + 8.0, fy)  # MCP1700
    lay.row(["Q1"], px + 15.0, fy)  # AO3401A
    for index, ref in enumerate(["C25", "C26", "C22", "C27", "C28", "C34"]):
        lay.row([ref], px, fy + index * 4.2)
    for index, ref in enumerate(["C7", "C9"]):
        lay.row([ref], px, fy + 25.0 + index * 7.5)
    for index, ref in enumerate(["C8", "C10"]):
        lay.row([ref], px + 8.1, fy + 25.0 + index * 7.5)
    lay.row(["U1"], px + 16.5, fy + 25.0)  # step LED driver

    # Display and jack: the display's four pads face the Pico's I2C pins, and
    # the jack overhangs the right cheek.
    lay.place_centre("DS1", _x1 - 16.25, y0 + 16.5, 0.0)
    lay.place_centre("J1", BOARD_W - 5.5, y0 + JACK_CY, 90.0)
    # The power toggle sits at the jack's left, so the pair reads as the
    # output corner; its legend goes above it.
    lay.place_centre("SW65", _x1 - 21.45, y0 + JACK_CY, 0.0)


def lay_steps(lay: Layout) -> None:
    """Sequencer row; the bender/octave block abuts its left.

    The sequencer frame is as wide as sixteen 1u cells plus the padding the
    steps need, so it fills the panel from the bender to the right edge; the
    bender takes what is left.
    """
    frame_width = 15 * KEY_PITCH + SW_COURT_W + 2 * FRAME_PAD
    frame_x = BOARD_W - EDGE - frame_width
    bender_x0 = EDGE
    lay.sequencer_centre = frame_x + frame_width / 2
    # The MX footprint's pad 1 is MX_ORIGIN_X left of the switch centre, and
    # the courtyard is half a switch wide beyond that.
    x0 = frame_x + FRAME_PAD + MX_ORIGIN_X + SW_COURT_W / 2
    for index, (switch, led) in enumerate(zip(STEPS, STEP_LEDS, strict=True)):
        x = x0 + index * KEY_PITCH
        lay.place(switch, x, STEP_Y, 0.0)
        lay.place(led, x - 3.81, STEP_LED_CY, 0.0)
    # The diode row fills the top strip, so the title goes in the free left
    # corner, level with the diodes rather than above them.
    lay.section("SEQUENCER", frame_x, frame_x + frame_width, LOWER,
                [*STEPS, *STEP_LEDS, *STEP_DIODES],
                top=LOWER[0] + TITLE_BAND)

    # The bender/octave block: the thumbstick at the left, then the direction
    # arrows, the octave switch and its vertical "- Octave +" scale.
    cy = LOWER[0] + TITLE_BAND + LOWER_CONTENT / 2
    stick_w = courtyard("J3", 180.0)[0]
    stick_x = bender_x0 + BOTTOM_PAD
    lay.place_centre("J3", stick_x + stick_w / 2, cy, 180.0)
    lay.stick_box = lay.box("J3")
    lay.switch_cx = frame_x - FRAME_PAD - 2.0 - SLOT_SW_W / 2
    lay.place_centre("SW66", lay.switch_cx, cy, 90.0)
    lay.bender = (bender_x0, frame_x, cy)
    # The title clears the stick body, which is the tallest thing in the band.
    lay.section("BENDER / OCTAVE", bender_x0, frame_x, LOWER, ("J3", "SW66"),
                top=LOWER[0] + TITLE_BAND)


def lay_keys(lay: Layout) -> None:
    # 19 cells across the panel: the first cell starts at x=0.
    x0 = KEY_PITCH / 2
    white_x = {name: x0 + i * KEY_PITCH for i, name in enumerate(WHITES)}
    for name, x in white_x.items():
        lay.place_centre(f"SW{silkscreen.KEYS.index(name) + 1}", x, WHITE_Y, 0.0)
    for name, left in BLACKS.items():
        lay.place_centre(f"SW{silkscreen.KEYS.index(name) + 1}",
                         white_x[left] + KEY_PITCH / 2, BLACK_Y, 0.0)


def lay_diodes(lay: Layout) -> None:
    """One through-hole 1N4148 in series with every switch, on the front.

    Each row is a butted line of DO-35 bodies: the key row sits between the
    sequencer and the black keys, the step row in the sequencer's top strip.
    """
    def row(refs, x_centre, y):
        x = x_centre - ((len(refs) - 1) * DIODE_PITCH + 9.8) / 2 + 1.09
        for ref in refs:
            lay.place(ref, x, y, 0.0)
            x += DIODE_PITCH

    row([f"D{i}" for i in range(1, 33)], BOARD_W / 2, KEY_DIODE_CY)
    row([f"D{i}" for i in range(33, 58)], lay.sequencer_centre, STEP_DIODE_CY)


def lay_feet(lay: Layout) -> None:
    """Seven adhesive feet on the back, in flat pad-free gaps.

    The feet are 10 mm bumpers, so each needs a 10 mm circle with no pad under
    it: a through-hole pad's solder would rock the foot.  The candidates are
    the four corners, the middle of the top edge, the middle of the board and
    the middle of the front edge; `free_spot` slides each one to the nearest
    clear point.
    """
    targets = [
        (14.0, 14.0), (BOARD_W - 14.0, 14.0),
        (14.0, BOARD_H - 14.0), (BOARD_W - 14.0, BOARD_H - 14.0),
        (BOARD_W / 2, 10.0), (BOARD_W / 2, BOARD_H * 0.5),
        (BOARD_W / 2, BOARD_H - 10.0),
    ]
    pads = [
        (pad.GetPosition().x / 1e6, pad.GetPosition().y / 1e6,
         max(pad.GetSize().x, pad.GetSize().y) / 2e6)
        for fp in lay.fps.values() for pad in fp.Pads()
    ]
    taken: list[tuple[float, float]] = []
    for index, target in enumerate(targets, start=1):
        x, y = free_spot(lay, target, pads, taken)
        taken.append((x, y))
        lay.place(f"H{index}", x, y, 0.0)


def free_spot(lay, target, pads, taken) -> tuple[float, float]:
    """The nearest point to `target` where a 10 mm foot clears every pad."""
    radius = 5.0 + 0.7  # the foot plus a hair, so its courtyard clears too
    best = None
    for dy in range(-44, 45):
        for dx in range(-44, 45):
            x, y = target[0] + dx * 0.5, target[1] + dy * 0.5
            if not inside(lay, x, y, radius):
                continue
            if any((x - other[0]) ** 2 + (y - other[1]) ** 2
                   < (2 * 6.0) ** 2 for other in taken):
                continue
            # The foot must clear the pad's own radius, not just its centre:
            # solder sitting proud of the mask is what would rock the board.
            if any((x - px) ** 2 + (y - py) ** 2 < (radius + pr) ** 2
                   for px, py, pr in pads):
                continue
            distance = (x - target[0]) ** 2 + (y - target[1]) ** 2
            if best is None or distance < best[0]:
                best = (distance, x, y)
    if best is None:
        raise SystemExit(f"no room for a foot near {target}")
    return best[1], best[2]


def inside(lay, x: float, y: float, radius: float) -> bool:
    """Is a circle of `radius` at (x, y) inside the rounded outline?"""
    if not (radius <= x <= BOARD_W - radius and radius <= y <= BOARD_H - radius):
        return False
    # The four corner arcs bite in only where the point is outward of the arc's
    # centre on both axes, i.e. inside the little corner square.
    corners = ((CORNER_R, CORNER_R, 1, 1),
               (BOARD_W - CORNER_R, CORNER_R, -1, 1),
               (CORNER_R, BOARD_H - CORNER_R, 1, -1),
               (BOARD_W - CORNER_R, BOARD_H - CORNER_R, -1, -1))
    for cx, cy, sx, sy in corners:
        dx, dy = (x - cx) * sx, (y - cy) * sy
        if dx < 0 and dy < 0 and (dx * dx + dy * dy) ** 0.5 > CORNER_R - radius:
            return False
    return True



# ---------------------------------------------------------------------------
# Graphics
# ---------------------------------------------------------------------------


def add_graphic(lay: Layout, shape, layer) -> None:
    """Add a board graphic, then move it to `layer`.

    `BOARD::Add` only asserts copper for a `PCB_SHAPE` in this KiCad build, so
    the shape is added on `F.Cu` and switched afterwards; the saved file is a
    plain outline or silkscreen line like any other.
    """
    shape.SetLayer(pcbnew.F_Cu)
    lay.board.Add(shape)
    shape.SetLayer(layer)


def edge_line(lay, x0, y0, x1, y1) -> None:
    shape = pcbnew.PCB_SHAPE(lay.board)
    shape.SetShape(pcbnew.SHAPE_T_SEGMENT)
    shape.SetStart(vec(x0, y0))
    shape.SetEnd(vec(x1, y1))
    shape.SetWidth(mm(0.1))
    add_graphic(lay, shape, pcbnew.Edge_Cuts)


def draw_outline(lay: Layout) -> None:
    """A rounded rectangle, drawn as short segments.

    An 8-segment corner is exact enough for a 1.6 mm board and unambiguous to
    everything that reads the outline afterwards, which is why this does not
    use `PCB_ARC`: its Python setters split the arc's centre, start and angle
    across fields in a way that is easy to get subtly wrong.
    """
    w, h, r = BOARD_W, BOARD_H, CORNER_R
    steps = 8
    points = [(r, 0.0), (w - r, 0.0)]

    def arc(cx, cy, a0, a1):
        for i in range(1, steps + 1):
            angle = math.radians(a0 + (a1 - a0) * i / steps)
            points.append((cx + r * math.cos(angle), cy + r * math.sin(angle)))

    arc(w - r, r, -90.0, 0.0)
    points.append((w, h - r))
    arc(w - r, h - r, 0.0, 90.0)
    points.append((r, h))
    arc(r, h - r, 90.0, 180.0)
    points.append((0.0, r))
    arc(r, r, 180.0, 270.0)

    for (x0, y0), (x1, y1) in pairwise(points):
        edge_line(lay, x0, y0, x1, y1)


def silk_line(lay, x0, y0, x1, y1, width=0.13, layer=pcbnew.F_SilkS) -> None:
    shape = pcbnew.PCB_SHAPE(lay.board)
    shape.SetShape(pcbnew.SHAPE_T_SEGMENT)
    shape.SetStart(vec(x0, y0))
    shape.SetEnd(vec(x1, y1))
    shape.SetWidth(mm(width))
    add_graphic(lay, shape, layer)


def silk_box(lay, x0, y0, x1, y1, width=0.13, layer=pcbnew.F_SilkS) -> None:
    silk_line(lay, x0, y0, x1, y0, width, layer)
    silk_line(lay, x1, y0, x1, y1, width, layer)
    silk_line(lay, x1, y1, x0, y1, width, layer)
    silk_line(lay, x0, y1, x0, y0, width, layer)


def _silk_text_item(lay, text, x, y, size, width, bold, layer,
                    align=pcbnew.GR_TEXT_H_ALIGN_CENTER, angle=0.0):
    item = pcbnew.PCB_TEXT(lay.board)
    item.SetText(text)
    item.SetLayer(layer)
    item.SetPosition(vec(x, y))
    item.SetTextSize(vec(size, size))
    item.SetTextThickness(mm(width if width is not None else size * 0.15))
    if bold:
        item.SetTextThickness(mm(size * 0.2))
    item.SetHorizJustify(align)
    item.SetVertJustify(pcbnew.GR_TEXT_V_ALIGN_CENTER)
    if angle:
        item.SetTextAngleDegrees(angle)
    return item


def silk_text(lay, text, x, y, size=1.2, width=None, bold=False,
              layer=pcbnew.F_SilkS, align=pcbnew.GR_TEXT_H_ALIGN_CENTER,
              record=False, angle=0.0) -> None:
    """Draw board text.  `angle` turns it (90 reads bottom to top); `record`
    keeps it in `lay.silks` for the web panel, which is only for the board's
    own titles, not the per-control legends `labels` holds."""
    item = _silk_text_item(lay, text, x, y, size, width, bold, layer, align,
                           angle)
    lay.board.Add(item)
    if record:
        lay.silks.append((text, x, y, size, bold,
                          int(align == pcbnew.GR_TEXT_H_ALIGN_LEFT), angle))


def silk_poly(lay, points, layer=pcbnew.F_SilkS) -> None:
    """A filled silk polygon, e.g. an arrowhead or the board's mark."""
    shape = pcbnew.PCB_SHAPE(lay.board)
    shape.SetShape(pcbnew.SHAPE_T_POLY)
    shape.SetPolyPoints([vec(x, y) for x, y in points])
    shape.SetFilled(True)
    shape.SetWidth(mm(0.0))
    add_graphic(lay, shape, layer)


def silk_arrow(lay, x0, y0, x1, y1, head=1.5, width=0.2) -> None:
    """A silk arrow from (x0, y0) to (x1, y1), head at the far end."""
    segments = [(x0, y0, x1, y1)]
    angle = math.atan2(y1 - y0, x1 - x0)
    for side in (+1, -1):
        a = angle + math.pi + side * math.radians(30)
        segments.append((x1, y1, x1 + head * math.cos(a), y1 + head * math.sin(a)))
    for segment in segments:
        silk_line(lay, *segment, width)
    lay.arrows.extend(segments)


def silk_checker(lay, x0: float, y0: float, x1: float, y1: float,
                 cell: float, layer=pcbnew.F_SilkS) -> None:
    """Fill a rectangle with a checkerboard of filled silk squares."""
    inner = cell * 0.86
    for row in range(int((y1 - y0) // cell)):
        for column in range(int((x1 - x0) // cell)):
            if (row + column) % 2:
                continue
            sx = x0 + column * cell + (cell - inner) / 2
            sy = y0 + row * cell + (cell - inner) / 2
            silk_poly(lay, [(sx, sy), (sx + inner, sy),
                            (sx + inner, sy + inner), (sx, sy + inner)], layer)


def draw_frames(lay: Layout) -> None:
    """Rule every section and print its title in the box's top left."""
    for title, x0, y0, x1, y1, title_y in lay.frames:
        silk_box(lay, x0, y0, x1, y1)
        if title:
            silk_text(lay, title, x0 + FRAME_PAD, title_y, 1.6, bold=True,
                      align=pcbnew.GR_TEXT_H_ALIGN_LEFT, record=True)


def draw_silkscreen(lay: Layout) -> None:
    """The whole front silk: frames and titles, legends, marks and the name."""
    draw_frames(lay)

    # The board's name sits in the farm's title strip.
    silk_text(lay, "pacopi rev A", lay.farm[0] + 1.5,
              lay.farm[1] + LOGO_BAND / 2, TITLE_SIZE, bold=True,
              align=pcbnew.GR_TEXT_H_ALIGN_LEFT, record=True)

    # The strip left of the VCO box is filled with a checkerboard, so the
    # margin reads as a panel rule rather than as blank board.
    lay.checker = (1.0, 30.5, ROW_X - 0.6, VOICE[1] - 1.2, 2.55)
    silk_checker(lay, *lay.checker)
    silk_text(lay, "SYNC", 6.0, 27.0, 1.0, bold=True, record=True)
    silk_text(lay, "CLOCK", 3.0, 28.5, 0.8, record=True)
    silk_text(lay, "RESET", 9.0, 28.5, 0.8, record=True)

    # The board's mark, in the free slot under the TRANSPORT title and left of
    # the key block: a plain tilde, one keyswitch wide, drawn with the text
    # tool so it is the character a reader already knows.
    logo_x = lay.transport_box[0] + FRAME_PAD + MX_H / 2
    # The free slot is the top left of the box: under the title, left of SAVE
    # and above ARP, so the mark centres on that slot rather than on the box.
    logo_y = (ROW_B[0] + TITLE_BAND + TRANSPORT_CY[1] - KEYCAP_W / 2) / 2
    silk_text(lay, "~", logo_x, logo_y, 14.0, bold=True, record=True)
    lay.logo = (logo_x, logo_y, MX_H / 2)

    draw_bender_marks(lay)

    for ref, part in PARTS.items():
        (x0, y0, x1, y1) = lay.box(ref)
        cx = (x0 + x1) / 2
        if part.kind == "pot":
            # What it does, and nothing else: the panel is read by a player,
            # who does not care which designator drives which mux channel.
            y = y1 + LABEL_DY
            silk_text(lay, silkscreen.function_label(ref, part.value),
                      cx, y, LABEL_H)
            lay.labels[ref] = (cx, y)
        elif part.kind == "step":
            # A step is labelled between its lamp and its button, where the
            # pair reads as one control.
            y = y0 - 3.92
            silk_text(lay, silkscreen.function_label(ref, part.value),
                      cx, y, LABEL_H)
            lay.labels[ref] = (cx, y)
        elif part.kind == "switch":
            if ref in TRANSPORT_REFS:
                # Transport keys wear a 1u keycap, so their legend sits below
                # the cap's front edge; the lamp took the room in between.
                cx, y = lay.labels[ref]
                silk_text(lay, silkscreen.function_label(ref, part.value),
                          cx, y, LABEL_H)
            elif ref == "J1":
                # Two right-aligned lines above the jack, so the label names
                # what the socket is rather than floating in the farm.
                cx = BOARD_W - 0.95
                y = y0 - 3.4
                silk_text(lay, silkscreen.JACK_LABEL, cx, y, LABEL_H,
                          align=pcbnew.GR_TEXT_H_ALIGN_RIGHT)
                lay.labels[ref] = (cx, y)
            elif ref == "SW65":
                # The power switch stands on its end beside the jack, so its
                # legend goes above it.
                cx, y = (x0 + x1) / 2, y0 - 1.7
                silk_text(lay, silkscreen.function_label(ref, part.value),
                          cx, y, LABEL_H)
                lay.labels[ref] = (cx, y)
            else:
                y = y1 + 2.9
                silk_text(lay, silkscreen.function_label(ref, part.value),
                          cx, y, LABEL_H)
                lay.labels[ref] = (cx, y)
        elif part.kind == "key":
            # The keycaps will carry the note names; the fab layer keeps them
            # for assembly, where the switches are what you place.  White keys
            # are 1.5u deep (28.575 mm) and black keys 1u (19.05 mm).
            label = silkscreen.function_label(ref, part.value)
            y = y0 - 2.5 - (8.5 if label in BLACKS else 0.0)
            silk_text(lay, label, cx, y, 1.0, layer=pcbnew.F_Fab)
            kc_w = BLACK_CAP_W if label in BLACKS else KEYCAP_W
            kc_d = BLACK_CAP_D if label in BLACKS else WHITE_CAP_D
            cy = (y0 + y1) / 2
            silk_box(lay, cx - kc_w / 2, cy - kc_d / 2,
                     cx + kc_w / 2, cy + kc_d / 2, 0.1, pcbnew.F_Fab)
        elif part.kind == "led":
            # Status lamps sit under their keys and step lamps above them, so
            # the switch label is the only text needed.
            pass
        elif part.kind == "display":
            pass  # the board's name already heads this box
        elif part.kind == "header":
            pass  # the frame title already says BENDER
        elif part.kind == "foot":
            pass  # the footprint's own ring is the whole mark


def draw_bender_marks(lay: Layout) -> None:
    """The bender's direction arrows and the octave switch's -/0/+ scale.

    Both sit in the gap between the stick and the switch, where a player reads
    them with a thumb on the stick.  Each axis is one double-headed arrow with
    its name hard against that arrow - PITCH under the horizontal one, FILTER
    under the vertical one - so the pair cannot be read across.
    """
    _x0, x1, cy = lay.bender
    gap_x = (lay.stick_box[2] + lay.box("SW66")[0]) / 2
    silk_arrow(lay, gap_x - 7.0, cy - 6.0, gap_x + 7.0, cy - 6.0, head=1.5)
    silk_arrow(lay, gap_x + 7.0, cy - 6.0, gap_x - 7.0, cy - 6.0, head=1.5)
    silk_text(lay, "PITCH", gap_x, cy - 3.5, 0.9, record=True)
    silk_arrow(lay, gap_x, cy + 7.4, gap_x, cy + 0.6, head=1.5)
    silk_arrow(lay, gap_x, cy + 0.6, gap_x, cy + 7.4, head=1.5)
    silk_text(lay, "FILTER", gap_x, cy + 9.4, 0.9, record=True)

    # The octave scale, read bottom to top so '-' is the switch's bottom throw.
    switch_right = lay.box("SW66")[2]
    silk_text(lay, "- Octave +", (switch_right + x1) / 2, cy, LABEL_H,
              angle=90.0, record=True)
    lay.scale_label = ((switch_right + x1) / 2, cy)


# ---------------------------------------------------------------------------
# Connectivity
# ---------------------------------------------------------------------------


def stamp_nets(lay: Layout) -> None:
    nets = {}
    for name in netlist.NETS:
        item = pcbnew.NETINFO_ITEM(lay.board, name)
        lay.board.Add(item)
        nets[name] = item

    for pin, name in netlist.PIN_NET.items():
        ref, _, pad = pin.rpartition(".")
        fp = lay.fps.get(ref)
        if fp is None:
            raise SystemExit(f"net {name}: no footprint {ref}")
        found = [p for p in fp.Pads() if str(p.GetNumber()) == pad]
        if not found:
            raise SystemExit(f"net {name}: {ref} has no pad {pad}")
        for p in found:
            p.SetNet(nets[name])

    stray = [
        f"{ref}.{pad.GetNumber()}({pad.GetNetname()})"
        for ref, fp in lay.fps.items()
        for pad in fp.Pads()
        if pad.GetNetname() and pad.GetNetname() not in netlist.NETS
    ]
    if stray:
        raise SystemExit(f"pads on nets the netlist does not have: {stray}")


# ---------------------------------------------------------------------------
# Checks: a layout is only useful if the parts sit where they cannot collide.
# ---------------------------------------------------------------------------


def check(lay: Layout) -> list[str]:
    problems = []
    boxes = {ref: lay.box(ref) for ref in lay.fps}

    # The audio jack and the Pico's micro-USB are edge-mounted parts; allow the
    # small courtyard overhang the footprint library expects.
    edge_parts = {"J1", "U8", "J4"}
    for ref, (x0, y0, x1, y1) in boxes.items():
        overhang_ok = ref in edge_parts and y0 >= -2.0
        right_ok = ref in edge_parts and x1 <= BOARD_W + 2.0
        left_ok = ref in edge_parts and x0 >= -2.0
        if ((x0 < 2.0 and not left_ok)
                or (x1 > BOARD_W - 2.0 and not right_ok)
                or y1 > BOARD_H - 2.0 or (y0 < 2.0 and not overhang_ok)):
            problems.append(
                f"{ref}: courtyard {x0:.1f},{y0:.1f}..{x1:.1f},{y1:.1f} is not "
                f"inside the {BOARD_W:.0f}x{BOARD_H:.0f} outline")

    refs = sorted(boxes)
    for index, a in enumerate(refs):
        ax0, ay0, ax1, ay1 = boxes[a]
        for b in refs[index + 1:]:
            # A foot is a mark on the bare back with no copper of its own, so
            # it may sit anywhere the front puts nothing but a body: what it
            # must not cover is a pad, and `lay_feet` places it clear of those.
            if PARTS[a].kind == "foot" or PARTS[b].kind == "foot":
                continue
            # Courtyards are keep-outs on both sides: a through-hole pad
            # exists on the front whether its part is soldered from the back
            # or not, so no two parts may claim the same board area.
            bx0, by0, bx1, by1 = boxes[b]
            if ax0 < bx1 and bx0 < ax1 and ay0 < by1 and by0 < ay1:
                area = min(ax1, bx1) - max(ax0, bx0)
                area *= min(ay1, by1) - max(ay0, by0)
                problems.append(f"{a} / {b}: courtyards overlap ({area:.1f} mm2)")

    pad_nets: dict[str, set[str]] = {}
    for ref, fp in lay.fps.items():
        for pad in fp.Pads():
            pos = pad.GetPosition()
            if not (0 < pos.x < mm(BOARD_W) and 0 < pos.y < mm(BOARD_H)):
                problems.append(f"{ref}.{pad.GetNumber()}: pad outside the outline")
            if pad.GetNetname():
                pad_nets.setdefault(pad.GetNetname(), set()).add(
                    f"{ref}.{pad.GetNumber()}")

    for name, pins in pad_nets.items():
        wanted = {f"{ref}.{pad}" for ref, pad in netlist.NETS[name]}
        if pins != wanted:
            problems.append(f"net {name}: pads {sorted(pins ^ wanted)} differ")
    return problems


def digest(board) -> str:
    """A hash of what the board *is*: refs, footprints, sides, placements and
    pad nets.

    KiCad gives every item a fresh UUID on each save and orders footprints by
    it, so two runs never produce the same bytes.  They do produce the same
    board, and this is the number that says so: `gen_pcb.py --check <board>`
    compares a committed board against a fresh run.
    """
    rows = []
    for fp in board.GetFootprints():
        pos = fp.GetPosition()
        pads = sorted(f"{pad.GetNumber()}={pad.GetNetname()}" for pad in fp.Pads())
        models = ";".join(
            f"{m.m_Filename}@{m.m_Offset.x},{m.m_Offset.y},{m.m_Offset.z}"
            f"@{m.m_Rotation.x},{m.m_Rotation.y},{m.m_Rotation.z}"
            f"@{m.m_Scale.x},{m.m_Scale.y},{m.m_Scale.z}"
            f"={m.m_Show}"
            for m in fp.Models()
        )
        rows.append("|".join((
            str(fp.GetReference()),
            f"{fp.GetFPID().GetLibNickname()}:{fp.GetFPID().GetLibItemName()}",
            str(fp.GetValue()),
            fp.GetLayerName(),
            f"{pos.x},{pos.y}",
            f"{fp.GetOrientationDegrees():.1f}",
            ",".join(pads),
            models,
        )))
    return hashlib.sha256("\n".join(sorted(rows)).encode()).hexdigest()[:16]


def summary(lay: Layout) -> str:
    front = [r for r, f in lay.fps.items() if f.GetLayer() == FRONT]
    feet = [r for r, f in lay.fps.items() if PARTS[r].kind == "foot"]
    pads = sum(len(list(f.Pads())) for f in lay.fps.values())
    nets = sum(1 for _ in lay.board.GetNetsByName())
    models = sum(1 for ref, fp in lay.fps.items()
                 if not ref.startswith("H") and len(list(fp.Models())))
    return (f"{len(lay.fps)} footprints ({len(front)} front, "
            f"{len(feet)} back feet), {pads} pads, {nets} nets, "
            f"{BOARD_W:.0f} x {BOARD_H:.2f} mm, {len(lay.frames)} sections, "
            f"{models} STEP models, 0 tracks")


def audit_models(lay: Layout) -> int:
    """Every component must carry the STEP model from its footprint library.

    Every placed component must carry a body; there are no bare mounting holes.
    """
    missing = [
        ref for ref, fp in lay.fps.items()
        if not ref.startswith("H") and len(list(fp.Models())) == 0
    ]
    if missing:
        raise SystemExit(f"components without a 3D model: {sorted(missing)}")
    return sum(1 for ref, fp in lay.fps.items()
               if not ref.startswith("H") and len(list(fp.Models())))


def build() -> Layout:
    """Draw the whole board: outline, parts, nets, silkscreen.

    Aborts with a list of offenders rather than returning a board that only
    looks finished: every part placed once, nothing overlapping, every net
    matching `hw/netlist.py`.
    """
    board = pcbnew.CreateEmptyBoard()
    lay = Layout(board)

    draw_outline(lay)
    lay_voice(lay)
    lay_sync(lay)
    lay_resistors(lay)
    lay_control(lay)
    lay_farm(lay)
    lay_steps(lay)
    lay_keys(lay)
    lay_diodes(lay)
    lay_feet(lay)
    lay.render_frames()

    missing = set(PARTS) - set(lay.pos)
    if missing:
        raise SystemExit(f"not placed: {sorted(missing)}")

    audit_models(lay)
    stamp_nets(lay)
    draw_silkscreen(lay)

    # Last, once nothing else allocates: the pcbnew binding keeps a reference
    # to the strings it is handed here, and a later allocation overwrites them
    # (leaving a footprint with a corrupted library id in the saved file).
    for ref, fp in lay.fps.items():
        lib, item = PARTS[ref].footprint.split(":", 1)
        fp.SetFPID(pcbnew.LIB_ID(lib, item))

    problems = check(lay)
    if problems:
        for problem in problems:
            print("ERROR:", problem)
        raise SystemExit(1)
    return lay


def main(argv: list[str]) -> int:
    if len(argv) > 1 and argv[1] == "--check":
        path = Path(argv[2]) if len(argv) > 2 else OUT
        committed = pcbnew.LoadBoard(str(path))
        fresh = build()
        if digest(committed) != digest(fresh.board):
            print(f"{path} does not match this generator: "
                  f"run python3 hw/gen_pcb.py")
            return 1
        print(f"{path} matches this generator ({digest(fresh.board)})")
        return 0

    out = Path(argv[1]) if len(argv) > 1 else OUT
    lay = build()
    out.parent.mkdir(parents=True, exist_ok=True)
    pcbnew.SaveBoard(str(out), lay.board)
    print("saved", out)
    print(" ", summary(lay))
    print("  unrouted: DRC reports unconnected items only")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
