#!/usr/bin/env python3
"""Author the local panel bodies as STEP, from plain polygon data.

KiCad's 3D viewer and its STEP export both want AP214.  Everything the panel
needs here is a polyhedron - a keycap box, a tapered cap, an octagonal
bushing, a lever - so this writes planar `ADVANCED_FACE`s on `PLANE`s with
`EDGE_LOOP` bounds: no splines, nothing for the importer to heal.  The result
is a few kB per body instead of the 20-160 kB the CAD exports run to, and it is
reproducible from this file rather than from someone's FreeCAD session.

The files land in `hw/3dshapes/` next to the hand-authored ones:

    keycap_1_5u_white.step  a white 1.5u-deep keycap, 18.4 x 28.575 x 9 mm
    keycap_1u_black.step    a black 1u keycap, 13.0 x 19.05 x 9 mm
    keycap_1u_grey.step     a grey 1u keycap for the step and transport keys
    toggle_dpdt.step        a panel-mount DPDT toggle: base, bushing, lever

    python3 hw/3dshapes/make_bodies.py      # rewrite the four generated bodies

Bodies are in KiCad's model frame (X/Y as the footprint's pad-1 axes with Y
pointing up, Z up from the board), the same frame as the other local bodies.
"""

from __future__ import annotations

import math
from pathlib import Path

HERE = Path(__file__).resolve().parent


# ---------------------------------------------------------------------------
# Solids: a face is an outward normal plus a vertex loop, counter-clockwise
# when seen from outside.
# ---------------------------------------------------------------------------

Face = tuple[tuple[float, float, float], list[tuple[float, float, float]]]


def prism(points: list[tuple[float, float]], z0: float, z1: float) -> list[Face]:
    """A faceted prism: `points` in XY, counter-clockwise, from z0 to z1."""
    faces: list[Face] = []
    bottom = [(x, y, z0) for x, y in points]
    top = [(x, y, z1) for x, y in points]
    faces.append(((0.0, 0.0, -1.0), list(reversed(bottom))))
    faces.append(((0.0, 0.0, 1.0), top))
    count = len(points)
    for index in range(count):
        nxt = (index + 1) % count
        (x0, y0), (x1, y1) = points[index], points[nxt]
        dx, dy = x1 - x0, y1 - y0
        length = math.hypot(dx, dy) or 1.0
        normal = (dy / length, -dx / length, 0.0)
        faces.append((normal, [
            bottom[index], bottom[nxt], top[nxt], top[index],
        ]))
    return faces


def box(x0: float, y0: float, z0: float,
        x1: float, y1: float, z1: float) -> list[Face]:
    return prism([(x0, y0), (x1, y0), (x1, y1), (x0, y1)], z0, z1)


def regular(n: int, radius: float, phase: float = 0.0) -> list[tuple[float, float]]:
    return [(radius * math.cos(phase + 2 * math.pi * i / n),
             radius * math.sin(phase + 2 * math.pi * i / n))
            for i in range(n)]


def translate(points: list[tuple[float, float]], dx: float, dy: float):
    return [(x + dx, y + dy) for x, y in points]


# ---------------------------------------------------------------------------
# The bodies.  A keycap is a taper above a straight skirt; the toggle is a
# base plate with an octagonal bushing (a circle at printing resolution) and a
# lever.
# ---------------------------------------------------------------------------

def keycap(width: float, depth: float, cx: float, cy: float) -> list[Face]:
    """A 1u-wide keycap of `depth`, centred on (cx, cy), 5..14 mm above the PCB."""
    skirt = 0.9
    half_w, half_d = width / 2, depth / 2
    faces = box(cx - half_w, cy - half_d, 5.0, cx + half_w, cy + half_d, 5.9)
    taper = 1.4  # the top is inset from the skirt on every side
    top = [
        (cx - half_w + taper, cy - half_d + taper),
        (cx + half_w - taper, cy - half_d + taper),
        (cx + half_w - taper, cy + half_d - taper),
        (cx - half_w + taper, cy + half_d - taper),
    ]
    bottom = [
        (cx - half_w, cy - half_d),
        (cx + half_w, cy - half_d),
        (cx + half_w, cy + half_d),
        (cx - half_w, cy + half_d),
    ]
    for index in range(4):
        nxt = (index + 1) % 4
        (x0, y0), (x1, y1) = bottom[index], bottom[nxt]
        dx, dy = x1 - x0, y1 - y0
        length = math.hypot(dx, dy) or 1.0
        faces.append(((dy / length, -dx / length, 0.0), [
            (x0, y0, skirt + 5.0), (x1, y1, skirt + 5.0),
            (top[nxt][0], top[nxt][1], 14.0), (top[index][0], top[index][1], 14.0),
        ]))
    faces.append(((0.0, 0.0, 1.0), [(x, y, 14.0) for x, y in top]))
    return faces


def toggle() -> list[Face]:
    """DPDT panel toggle: a 10 x 10 base, a Ø6.35 bushing, a 12 mm lever."""
    faces = box(-5.0, -5.0, 0.0, 5.0, 5.0, 3.2)
    bushing = translate(regular(16, 3.175), 0.0, 0.0)
    faces += prism(bushing, 3.2, 8.0)
    # A threaded nut flat on top of the nut plate, and the lever above it.
    faces += prism(translate(regular(16, 4.75), 0.0, 0.0), 3.2, 5.6)
    faces += prism([(-1.1, -1.1), (1.1, -1.1), (1.1, 1.1), (-1.1, 1.1)], 8.0, 15.0)
    faces += prism([(-2.2, -1.1), (2.2, -1.1), (2.2, 1.1), (-2.2, 1.1)], 15.0, 18.5)
    return faces


# ---------------------------------------------------------------------------
# STEP writing
# ---------------------------------------------------------------------------

class Writer:
    """Collects STEP entities; `add` returns the instance reference (`#12`),
    so every interpolation of an id is already legal STEP syntax."""

    def __init__(self) -> None:
        self.lines: list[str] = []
        self.count = 0

    def add(self, text: str) -> str:
        self.count += 1
        ref = f"#{self.count}"
        self.lines.append(f"{ref} = {text};")
        return ref


def point(w: Writer, x: float, y: float, z: float) -> str:
    return w.add(f"CARTESIAN_POINT('',({x:.4f},{y:.4f},{z:.4f}))")


def direction(w: Writer, x: float, y: float, z: float) -> str:
    length = math.sqrt(x * x + y * y + z * z) or 1.0
    return w.add(f"DIRECTION('',({x / length:.6f},{y / length:.6f},"
                 f"{z / length:.6f}))")


def solid(w: Writer, name: str, faces: list[Face]) -> str:
    """Write one planar-faced solid and return its MANIFOLD_SOLID_BREP id.

    Every face is an `ADVANCED_FACE` on a `PLANE` with an `EDGE_LOOP`: the
    classic BREP form, which every STEP reader including KiCad's own accepts.
    """
    def key(a, b):
        return (round(a[0], 4), round(a[1], 4), round(a[2], 4),
                round(b[0], 4), round(b[1], 4), round(b[2], 4))

    # One edge curve per geometric edge, in a fixed direction.
    edges: dict[tuple, str] = {}
    verts: dict[tuple, str] = {}

    def vertex(p):
        k = (round(p[0], 4), round(p[1], 4), round(p[2], 4))
        if k not in verts:
            verts[k] = w.add(f"VERTEX_POINT('',{point(w, *p)})")
        return verts[k]

    def edge(a, b):
        k = key(a, b)
        if k not in edges:
            va, vb = vertex(a), vertex(b)
            dx, dy, dz = b[0] - a[0], b[1] - a[1], b[2] - a[2]
            line_dir = direction(w, dx, dy, dz)
            magnitude = math.sqrt(dx * dx + dy * dy + dz * dz)
            vector = w.add(f"VECTOR('',{line_dir},{magnitude:.6f})")
            line = w.add(f"LINE('',{point(w, *a)},{vector})")
            edges[k] = w.add(f"EDGE_CURVE('',{va},{vb},{line},.T.)")
        return edges[k]

    face_ids = []
    for normal, loop in faces:
        oriented = []
        for index in range(len(loop)):
            a, b = loop[index], loop[(index + 1) % len(loop)]
            if key(a, b) in edges:
                oriented.append(
                    w.add(f"ORIENTED_EDGE('',*,*,{edges[key(a, b)]},.T.)"))
            else:
                oriented.append(w.add(f"ORIENTED_EDGE('',*,*,{edge(a, b)},.F.)"))
        edge_loop = w.add(f"EDGE_LOOP('',({','.join(oriented)}))")
        bound = w.add(f"FACE_OUTER_BOUND('',{edge_loop},.T.)")
        ref = (0.0, 1.0, 0.0) if abs(normal[0]) > 0.9 else (1.0, 0.0, 0.0)
        placement = w.add(f"AXIS2_PLACEMENT_3D('',{point(w, *loop[0])},"
                          f"{direction(w, *normal)},{direction(w, *ref)})")
        plane = w.add(f"PLANE('',{placement})")
        face_ids.append(w.add(f"ADVANCED_FACE('',({bound}),{plane},.T.)"))
    shell = w.add(f"CLOSED_SHELL('',({','.join(face_ids)}))")
    return w.add(f"MANIFOLD_SOLID_BREP('{name}',{shell})")


def rgb(colour: tuple[int, int, int]) -> tuple[float, float, float]:
    """0-255 sRGB to the 0-1 floats STEP wants."""
    return tuple(channel / 255 for channel in colour)  # type: ignore[return-value]


def write_step(path: Path, name: str,
               bodies: list[tuple[str, list[Face]]],
               colour: tuple[int, int, int] | None = None) -> None:
    w = Writer()
    app = w.add("APPLICATION_CONTEXT('core data for automotive mechanical "
                "design processes')")
    w.add(f"APPLICATION_PROTOCOL_DEFINITION('international standard',"
          f"'automotive_design',2000,{app})")
    prod_ctx = w.add(f"PRODUCT_CONTEXT('',{app},'mechanical')")
    product = w.add(f"PRODUCT('{name}','{name}','',({prod_ctx}))")
    formation = w.add(f"PRODUCT_DEFINITION_FORMATION('','',{product})")
    def_ctx = w.add(f"PRODUCT_DEFINITION_CONTEXT('part definition',{app},'design')")
    definition = w.add(f"PRODUCT_DEFINITION('design','',{formation},{def_ctx})")
    shape_def = w.add(f"PRODUCT_DEFINITION_SHAPE('','',{definition})")
    origin = w.add("AXIS2_PLACEMENT_3D('',"
                   f"{point(w, 0, 0, 0)},{direction(w, 0, 0, 1)},"
                   f"{direction(w, 1, 0, 0)})")
    unit_len = w.add("( LENGTH_UNIT() NAMED_UNIT(*) SI_UNIT(.MILLI.,.METRE.) )")
    unit_ang = w.add("( NAMED_UNIT(*) PLANE_ANGLE_UNIT() SI_UNIT($,.RADIAN.) )")
    unit_sol = w.add("( NAMED_UNIT(*) SI_UNIT($,.STERADIAN.) SOLID_ANGLE_UNIT() )")
    uncertainty = w.add(
        f"UNCERTAINTY_MEASURE_WITH_UNIT(LENGTH_MEASURE(1.E-06),{unit_len},"
        "'distance_accuracy_value','confusion accuracy')")
    # The context has to be the full complex instance (geometry, uncertainty,
    # units *and* REPRESENTATION_CONTEXT), or OCC's reader drops the file.
    rep_ctx = w.add(f"( GEOMETRIC_REPRESENTATION_CONTEXT(3) "
                    f"GLOBAL_UNCERTAINTY_ASSIGNED_CONTEXT(({uncertainty})) "
                    f"GLOBAL_UNIT_ASSIGNED_CONTEXT(({unit_len},{unit_ang},"
                    f"{unit_sol})) REPRESENTATION_CONTEXT('Context #1',"
                    "'3D Context with UNIT and UNCERTAINTY') )")
    solids = [solid(w, part, faces) for part, faces in bodies]
    items = [origin] + solids
    rep = w.add("ADVANCED_BREP_SHAPE_REPRESENTATION('',"
                f"({','.join(items)}),{rep_ctx})")
    w.add(f"SHAPE_DEFINITION_REPRESENTATION({shape_def},{rep})")
    if colour is not None:
        # A colour the 3D viewer can show: STYLED_ITEMs on the geometric
        # presentation representation, which is how a STEP carries a material.
        r, g, b = rgb(colour)
        shade = w.add(f"COLOUR_RGB('',{r:.4f},{g:.4f},{b:.4f})")
        fill = w.add(f"FILL_AREA_STYLE_COLOUR('',{shade})")
        area = w.add(f"FILL_AREA_STYLE('',({fill}))")
        surface = w.add(f"SURFACE_STYLE_FILL_AREA({area})")
        side = w.add(f"SURFACE_SIDE_STYLE('',({surface}))")
        usage = w.add(f"SURFACE_STYLE_USAGE(.BOTH.,{side})")
        style = w.add(f"PRESENTATION_STYLE_ASSIGNMENT(({usage}))")
        styled = [w.add(f"STYLED_ITEM('',({style}),{item})") for item in solids]
        w.add(f"MECHANICAL_DESIGN_GEOMETRIC_PRESENTATION_REPRESENTATION('',"
              f"({','.join(styled)}),{rep_ctx})")

    head = [
        "ISO-10303-21;",
        "HEADER;",
        "FILE_DESCRIPTION(('pacopi panel body'),'2;1');",
        (f"FILE_NAME('{path.name}','2026-11-30T00:00:00',('pacopi'),(''),"
         f"'hw/3dshapes/make_bodies.py','pacopi','');"),
        "FILE_SCHEMA(('AUTOMOTIVE_DESIGN { 1 0 10303 214 1 1 1 1 }'));",
        "ENDSEC;",
        "DATA;",
    ]
    tail = ["ENDSEC;", "END-ISO-10303-21;"]
    path.write_text("\n".join(head + w.lines + tail) + "\n")


def main() -> int:
    # The MX switch's stem sits at footprint (-2.54, +5.08) and the model frame
    # is Y-up, so the cap that covers it is centred at model Y -5.08.
    cx, cy = -2.54, -5.08
    white, black, grey = (236, 233, 222), (40, 40, 38), (128, 130, 128)
    write_step(HERE / "keycap_1_5u_white.step", "keycap_1_5u_white",
               [("cap", keycap(18.4, 28.575, cx, cy))], white)
    # A black keycap is narrower than a white one so it clears its neighbours,
    # exactly as the panel's fab layer draws it (13 x 19.05 mm).
    write_step(HERE / "keycap_1u_black.step", "keycap_1u_black",
               [("cap", keycap(13.0, 19.05, cx, cy))], black)
    write_step(HERE / "keycap_1u_grey.step", "keycap_1u_grey",
               [("cap", keycap(18.4, 19.05, cx, cy))], grey)
    # The toggle's pads are pads 1..6; its body sits over them.
    write_step(HERE / "toggle_dpdt.step", "toggle_dpdt",
               [("toggle", toggle())], (60, 60, 62))
    print("wrote keycap_1_5u_white.step, keycap_1u_black.step, "
          "keycap_1u_grey.step and toggle_dpdt.step")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
