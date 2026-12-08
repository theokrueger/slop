#!/usr/bin/env python3
"""Generate the turnkey BOM, CPL and exclusion list from `parts.csv`.

`hw/assembly/parts.csv` is the assembly source of truth. It names every board
reference, marks it Placed, Loose, User-supplied or DNP, and carries the MPN and
manufacturer an assembly house needs. This script expands the designator
ranges, checks that every board reference is accounted for exactly once, and
writes:

    hw/assembly/bom.csv       placed and loose parts
    hw/assembly/cpl.csv       one row per placed reference
    hw/assembly/excluded.csv  user-supplied and DNP references

CPL coordinates are millimetres from the board's lower-left edge, with Y up.
Rotations are KiCad's counter-clockwise degrees. Positions are courtyard
centres, which is also the physical centre for these footprints.
"""

from __future__ import annotations

import argparse
import csv
import re
import sys
from pathlib import Path

try:
    import pcbnew
except ImportError:  # Debian/Ubuntu KiCad bindings
    sys.path.append("/usr/lib/python3/dist-packages")
    import pcbnew  # type: ignore[import-not-found]

HERE = Path(__file__).resolve().parent
ASSEMBLY = HERE / "assembly"
BOARD = HERE / "kicad" / "pacopi.kicad_pcb"
PARTS = ASSEMBLY / "parts.csv"

BOM_FIELDS = [
    "Designator", "Comment", "Footprint", "Quantity", "MPN", "Manufacturer",
    "Supplier", "SupplierPart", "Placement", "Notes",
]
CPL_FIELDS = ["Designator", "Mid X", "Mid Y", "Layer", "Rotation"]
EXCLUDED_FIELDS = ["Designators", "Reason", "Notes"]

RANGE = re.compile(r"([A-Za-z]+)(\d+)-([A-Za-z]*)(\d+)")


def expand(designators: str) -> list[str]:
    """Expand `R1-R3,R5` style designator lists."""
    refs: list[str] = []
    for entry in designators.split(","):
        entry = entry.strip()
        if not entry or entry == "-":
            continue
        match = RANGE.fullmatch(entry)
        if match and match.group(3) in ("", match.group(1)):
            prefix = match.group(1)
            start, end = int(match.group(2)), int(match.group(4))
            if end < start:
                raise SystemExit(f"descending designator range: {entry}")
            refs.extend(f"{prefix}{number}" for number in range(start, end + 1))
        else:
            refs.append(entry)
    return refs


def ref_key(ref: str) -> tuple[str, int]:
    match = re.fullmatch(r"([A-Za-z]+)(\d+)", ref)
    return (match.group(1), int(match.group(2))) if match else (ref, 0)


def read_parts(path: Path) -> list[dict[str, str]]:
    with path.open(newline="") as handle:
        rows = list(csv.DictReader(handle))
    if not rows:
        raise SystemExit(f"{path}: no parts")
    required = {
        "Designators", "Comment", "Quantity", "MPN", "Manufacturer",
        "Supplier", "SupplierPart", "Placement", "Notes",
    }
    missing = required - set(rows[0])
    if missing:
        raise SystemExit(f"{path}: missing columns {sorted(missing)}")
    return rows


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Generate the assembly package.")
    parser.add_argument("--board", type=Path, default=BOARD)
    parser.add_argument("--parts", type=Path, default=PARTS)
    parser.add_argument("--out", type=Path, default=ASSEMBLY)
    args = parser.parse_args(argv[1:])

    board = pcbnew.LoadBoard(str(args.board))
    footprints = {str(fp.GetReference()): fp for fp in board.GetFootprints()}
    rows = read_parts(args.parts)

    covered: dict[str, str] = {}
    records: list[tuple[dict[str, str], list[str], str]] = []
    duplicates: list[str] = []
    for row in rows:
        placement = row["Placement"].strip()
        if placement not in {"Placed", "Loose", "User", "DNP"}:
            raise SystemExit(f"{row['Designators']}: bad Placement {placement!r}")
        refs = expand(row["Designators"])
        if placement == "Placed" and not refs:
            raise SystemExit(f"{row['Comment']}: Placed row has no designator")
        for ref in refs:
            if ref in covered:
                duplicates.append(ref)
            covered[ref] = placement
        records.append((row, refs, placement))

    board_refs = set(footprints)
    missing = sorted(board_refs - set(covered))
    extra = sorted(set(covered) - board_refs)
    if missing:
        raise SystemExit(f"board references missing from parts.csv: {missing}")
    if duplicates:
        raise SystemExit(f"duplicate designators: {sorted(set(duplicates))}")

    placed = sorted(
        [ref for ref, placement in covered.items()
         if placement == "Placed" and ref in board_refs],
        key=ref_key,
    )
    loose = sorted(
        [ref for ref, placement in covered.items()
         if placement == "Loose" and ref in board_refs],
        key=ref_key,
    )
    user = sorted(
        [ref for ref, placement in covered.items()
         if placement == "User" and ref in board_refs],
        key=ref_key,
    )
    dnp = sorted(
        [ref for ref, placement in covered.items()
         if placement == "DNP" and ref in board_refs],
        key=ref_key,
    )
    for ref in placed:
        fp = footprints[ref]
        if fp.GetLayer() != pcbnew.F_Cu:
            raise SystemExit(f"placed reference {ref} is not on the front")

    bom_rows: list[dict[str, str]] = []
    for row, refs, placement in records:
        if placement not in {"Placed", "Loose"}:
            continue
        quantity_text = row["Quantity"].strip()
        if quantity_text:
            try:
                quantity = int(quantity_text)
            except ValueError as error:
                raise SystemExit(
                    f"{row['Designators']}: bad quantity {quantity_text!r}"
                ) from error
        else:
            quantity = len(refs)
        if quantity <= 0:
            raise SystemExit(f"{row['Designators']}: quantity {quantity}")
        # U8 is two 1x20 sockets sharing one board pad row set.
        if (placement == "Placed" and refs and quantity != len(refs)
                and not (len(refs) == 1
                         and row["Comment"].startswith("2x 1x20"))):
            raise SystemExit(
                f"{row['Designators']}: quantity {quantity} != "
                f"{len(refs)} designators")
        footprint = "-"
        if placement == "Placed":
            fp = footprints[refs[0]]
            footprint = (
                f"{fp.GetFPID().GetLibNickname()}:"
                f"{fp.GetFPID().GetLibItemName()}"
            )
        bom_rows.append({
            "Designator": ",".join(refs) if refs else row["Designators"],
            "Comment": row["Comment"],
            "Footprint": footprint,
            "Quantity": str(quantity),
            "MPN": row["MPN"],
            "Manufacturer": row["Manufacturer"],
            "Supplier": row["Supplier"],
            "SupplierPart": row["SupplierPart"],
            "Placement": placement,
            "Notes": row["Notes"],
        })
    bom_rows.sort(key=lambda item: ref_key(item["Designator"].split(",")[0]))

    edges = board.GetBoardEdgesBoundingBox()
    left, bottom = edges.GetLeft(), edges.GetBottom()
    width = (edges.GetRight() - left) / 1e6
    height = (bottom - edges.GetTop()) / 1e6
    cpl_rows: list[dict[str, str]] = []
    for ref in placed:
        fp = footprints[ref]
        box = fp.GetCourtyard(pcbnew.F_CrtYd).BBox()
        if box.GetWidth() > 0 and box.GetHeight() > 0:
            x_nm = (box.GetLeft() + box.GetRight()) / 2
            y_nm = (box.GetTop() + box.GetBottom()) / 2
        else:
            position = fp.GetPosition()
            x_nm, y_nm = position.x, position.y
        x = (x_nm - left) / 1e6
        y = (bottom - y_nm) / 1e6
        if not (-0.01 <= x <= width + 0.01 and -0.01 <= y <= height + 0.01):
            raise SystemExit(
                f"{ref}: CPL position {x:.2f},{y:.2f} is outside "
                f"{width:.2f}x{height:.2f}"
            )
        rotation = fp.GetOrientationDegrees() % 360
        if abs(rotation - 360) < 1e-9:
            rotation = 0.0
        layer = "Top" if fp.GetLayer() == pcbnew.F_Cu else "Bottom"
        cpl_rows.append({
            "Designator": ref,
            "Mid X": f"{x:.4f}",
            "Mid Y": f"{y:.4f}",
            "Layer": layer,
            "Rotation": f"{rotation:.4f}",
        })

    excluded_rows: list[dict[str, str]] = []
    for row, refs, placement in records:
        if placement not in {"User", "DNP"}:
            continue
        excluded_rows.append({
            "Designators": ",".join(refs) if refs else row["Designators"],
            "Reason": "DNP" if placement == "DNP" else "User supplied",
            "Notes": row["Notes"],
        })

    args.out.mkdir(parents=True, exist_ok=True)
    for name, fields, data in (
        ("bom.csv", BOM_FIELDS, bom_rows),
        ("cpl.csv", CPL_FIELDS, cpl_rows),
        ("excluded.csv", EXCLUDED_FIELDS, excluded_rows),
    ):
        with (args.out / name).open("w", newline="") as handle:
            writer = csv.DictWriter(handle, fieldnames=fields)
            writer.writeheader()
            writer.writerows(data)

    print(
        f"board refs {len(board_refs)}: placed {len(placed)}, loose {len(loose)}, "
        f"user {len(user)}, DNP {len(dnp)}"
    )
    if extra:
        print(f"non-board designators: {', '.join(extra)}")
    print(
        f"wrote {args.out / 'bom.csv'}, {args.out / 'cpl.csv'}, "
        f"{args.out / 'excluded.csv'} ({len(cpl_rows)} CPL rows)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
