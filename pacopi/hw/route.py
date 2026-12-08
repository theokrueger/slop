#!/usr/bin/env python3
"""Autoroute a placed board, then fill both layers with ground copper.

    python3 hw/route.py
    python3 hw/route.py --passes 20 --board path.kicad_pcb --keep

Set `FREEROUTING_JAR` if the KiCad Freerouting plugin is installed elsewhere.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import tempfile
from pathlib import Path

try:
    import pcbnew
except ImportError:  # Debian/Ubuntu KiCad bindings
    sys.path.append("/usr/lib/python3/dist-packages")
    import pcbnew  # type: ignore[import-not-found]


def mm(value: float) -> int:
    return round(value * 1_000_000)

HERE = Path(__file__).resolve().parent
BOARD = HERE / "kicad" / "pacopi.kicad_pcb"

# The generator's DSN rules and the wider rules asked of the router, in the
# 0.1 um units a Specctra design uses.  `MIN_TRACK_MM` matches the board's
# minimum track width, so its DRC accepts everything the router places.
RULES = {"clearance": "(clearance 200)", "width": "(width 200)"}
ROUTE_CLEARANCE = "(clearance 250)"
ROUTE_WIDTH = "(width 250)"
MIN_TRACK_MM = 0.2
ZONE_EDGE_CLEARANCE_MM = 0.5
ZONE_CLEARANCE_MM = 0.25
ZONE_THERMAL_GAP_MM = 0.2
ZONE_THERMAL_SPOKE_MM = 0.3
# These dense pads cannot fit two thermal spokes; keep them solid.
SOLID_GROUND_PADS = {
    ("C13", "2"), ("C21", "2"), ("C25", "2"), ("C31", "2"),
    ("C34", "2"), ("SW71", "1"), ("U3", "4"), ("U3", "5"),
    ("U8", "13"), ("U10", "1"),
}

# The KiCad plugin's jar is the supported way to get Freerouting; a plain
# `freerouting.jar` on the PATH works too.
JAR_GLOBS = [
    Path.home() / ".local/share/kicad/10.0/3rdparty/plugins/"
    "app_freerouting_kicad-plugin/jar/freerouting-*.jar",
    Path("/usr/share/kicad/3rdparty/plugins/app_freerouting_kicad-plugin/jar/"
         "freerouting-*.jar"),
]


def find_jar() -> Path:
    env = os.environ.get("FREEROUTING_JAR")
    if env:
        return Path(env).expanduser()
    found = sorted(jar for pattern in JAR_GLOBS for jar in pattern.parent.glob(
        pattern.name))
    if not found:
        raise SystemExit("no freerouting jar found; set FREEROUTING_JAR")
    return found[-1]


def fill_ground_planes(board: pcbnew.BOARD) -> list[float]:
    """Pour GND with through-hole thermal reliefs; return filled areas."""
    ground = board.FindNet("GND")
    if ground is None:
        raise SystemExit("cannot pour ground planes: board has no GND net")

    bounds = board.GetBoardEdgesBoundingBox()
    inset = mm(ZONE_EDGE_CLEARANCE_MM)

    # Regeneration must not accumulate duplicate pours or retain stale fill.
    for zone in list(board.Zones()):
        if zone.GetNetname() == "GND":
            board.Remove(zone)

    corners = [
        (bounds.GetLeft() + inset, bounds.GetTop() + inset),
        (bounds.GetRight() - inset, bounds.GetTop() + inset),
        (bounds.GetRight() - inset, bounds.GetBottom() - inset),
        (bounds.GetLeft() + inset, bounds.GetBottom() - inset),
    ]
    zones = []
    for layer in (pcbnew.F_Cu, pcbnew.B_Cu):
        zone = pcbnew.ZONE(board)
        zone.SetLayer(layer)
        zone.SetNetCode(ground.GetNetCode())
        zone.SetLocalClearance(mm(ZONE_CLEARANCE_MM))
        zone.SetMinThickness(mm(0.25))
        # Through-hole pads get thermal reliefs so they can be hand-soldered;
        # SMD pads remain solid. Two dense decoupling pads below cannot fit
        # two spokes and are overridden to solid after the zones are added.
        zone.SetPadConnection(pcbnew.ZONE_CONNECTION_THT_THERMAL)
        zone.SetThermalReliefGap(mm(ZONE_THERMAL_GAP_MM))
        zone.SetThermalReliefSpokeWidth(mm(ZONE_THERMAL_SPOKE_MM))
        # Isolated slivers add no return path and are flagged by DRC.
        zone.SetIslandRemovalMode(pcbnew.ISLAND_REMOVAL_MODE_ALWAYS)
        outline = zone.Outline()
        outline.NewOutline()
        for x, y in corners:
            outline.Append(x, y)
        board.Add(zone)
        zones.append(zone)

    for ref, pad_number in SOLID_GROUND_PADS:
        footprint = board.FindFootprintByReference(ref)
        if footprint is None:
            raise SystemExit(f"ground-plane override: no {ref}")
        for pad in footprint.Pads():
            if str(pad.GetNumber()) == pad_number:
                pad.SetLocalZoneConnection(pcbnew.ZONE_CONNECTION_FULL)

    pcbnew.ZONE_FILLER(board).Fill(board.Zones())
    areas = [zone.GetFilledArea() / 1e12 for zone in zones]
    if any(area <= 0 for area in areas):
        raise SystemExit("ground-plane fill produced an empty layer")
    return areas


def route(board_path: Path, passes: int, workdir: Path) -> None:
    jar = find_jar()
    board = pcbnew.LoadBoard(str(board_path))
    dsn = workdir / "board.dsn"
    ses = workdir / "board.ses"
    if not pcbnew.ExportSpecctraDSN(board, str(dsn)):
        raise SystemExit(f"cannot export {dsn}")
    # Freerouting works on a 0.1 um grid and rounds its own clearances down, so
    # ask the DSN for more room than KiCad requires: the session then passes
    # DRC at the board's 0.2 mm rule instead of landing 2 um short of it.
    text = dsn.read_text()
    for old, new in ((RULES["clearance"], ROUTE_CLEARANCE),
                     (RULES["width"], ROUTE_WIDTH)):
        text = text.replace(old, new)
    dsn.write_text(text)
    cmd = [
        "java", "-jar", str(jar),
        "-de", str(dsn),
        "-do", str(ses),
        "-mp", str(passes),
    ]
    print("$", " ".join(cmd))
    result = subprocess.run(cmd, check=False)
    if result.returncode != 0 or not ses.exists():
        raise SystemExit(f"freerouting failed (exit {result.returncode})")
    if not pcbnew.ImportSpecctraSES(board, str(ses)):
        raise SystemExit(f"cannot import {ses}")
    # Freerouting writes short pad-entry stubs at its own minimum width; the
    # board's rule is 0.2 mm, so clamp anything thinner up.  Vias carry their
    # own drill and annular ring, so they are left alone.
    for track in board.GetTracks():
        if isinstance(track, pcbnew.PCB_VIA):
            continue
        if track.GetWidth() < mm(MIN_TRACK_MM):
            track.SetWidth(mm(MIN_TRACK_MM))
    areas = fill_ground_planes(board)
    pcbnew.SaveBoard(str(board_path), board)
    print(f"filled GND planes: front {areas[0]:.0f} mm², back {areas[1]:.0f} mm²")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Route the panel.")
    parser.add_argument("--board", type=Path, default=BOARD,
                        help=f"board to route (default: {BOARD})")
    parser.add_argument("--passes", type=int, default=20,
                        help="maximum routing/optimisation passes (default: 20)")
    parser.add_argument("--keep", action="store_true",
                        help="keep the .dsn/.ses files next to the board")
    args = parser.parse_args(argv[1:])

    if args.keep:
        workdir = args.board.parent
        route(args.board, args.passes, workdir)
    else:
        with tempfile.TemporaryDirectory(prefix="pacopi-route-") as tmp:
            route(args.board, args.passes, Path(tmp))
    board = pcbnew.LoadBoard(str(args.board))
    tracks = len(list(board.GetTracks()))
    print(f"routed {args.board}: {tracks} track segments/vias")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
