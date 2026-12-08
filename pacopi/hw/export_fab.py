#!/usr/bin/env python3
"""Build the uploadable turnkey package: Gerbers, drill, BOM, CPL and notes.

    python3 hw/export_fab.py

The board must already be placed and routed (`hw/route.py`). This script runs
DRC, regenerates the assembly BOM/CPL from `hw/assembly/parts.csv`, exports a
minimal Gerber/drill set, copies the assembly README, and zips the result as
`hw/assembly/pacopi-assembly.zip`.
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
BOARD = HERE / "kicad" / "pacopi.kicad_pcb"
ASSEMBLY = HERE / "assembly"
OUT = ASSEMBLY / "fab"
ZIP = ASSEMBLY / "pacopi-assembly.zip"

LAYERS = (
    "F.Cu,B.Cu,F.Mask,B.Mask,F.Paste,B.Paste,"
    "F.Silkscreen,B.Silkscreen,F.Fab,B.Fab,Edge.Cuts"
)


def run(command: list[str]) -> None:
    print("$", " ".join(command))
    result = subprocess.run(command, check=False)
    if result.returncode != 0:
        raise SystemExit(f"command failed ({result.returncode})")


def check_drc(board: Path, out: Path) -> None:
    report = out / "drc.json"
    run([
        "kicad-cli", "pcb", "drc", "--format", "json", "--severity-all",
        "--output", str(report), str(board),
    ])
    try:
        data = json.loads(report.read_text())
    except (OSError, json.JSONDecodeError) as error:
        raise SystemExit(f"cannot read DRC report {report}: {error}") from error
    violations = data.get("violations", [])
    unconnected = data.get("unconnected_items", [])
    if violations or unconnected:
        for item in violations:
            print(f"DRC: {item.get('severity')}: {item.get('description')}")
        for item in unconnected:
            print(f"unconnected: {item.get('description')}")
        raise SystemExit(
            f"board is not assembly-clean: {len(violations)} violations, "
            f"{len(unconnected)} unconnected"
        )
    print("DRC: 0 violations, 0 unconnected")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Export the turnkey package.")
    parser.add_argument("--board", type=Path, default=BOARD)
    parser.add_argument("--out", type=Path, default=OUT)
    parser.add_argument("--zip", type=Path, default=ZIP)
    args = parser.parse_args(argv[1:])

    if not args.board.exists():
        raise SystemExit(
            f"{args.board} does not exist; run hw/gen_pcb.py and hw/route.py"
        )
    if args.out.exists():
        try:
            shutil.rmtree(args.out)
        except OSError as error:
            raise SystemExit(f"cannot clear {args.out}: {error}") from error
    args.out.mkdir(parents=True)

    check_drc(args.board, args.out)
    run([
        "kicad-cli", "pcb", "export", "gerbers", "--layers", LAYERS,
        "--output", f"{args.out}/", str(args.board),
    ])
    run([
        "kicad-cli", "pcb", "export", "drill",
        "--output", f"{args.out}/", str(args.board),
    ])
    run([
        sys.executable, str(HERE / "export_assembly.py"),
        "--board", str(args.board), "--out", str(args.out),
    ])
    try:
        shutil.copy(ASSEMBLY / "README.md", args.out / "README.md")
    except OSError as error:
        raise SystemExit(f"cannot copy assembly README: {error}") from error

    if args.zip.exists():
        args.zip.unlink()
    with zipfile.ZipFile(args.zip, "w", zipfile.ZIP_DEFLATED) as archive:
        for path in sorted(args.out.rglob("*")):
            if path.is_file():
                archive.write(path, path.relative_to(args.out))
    print(f"wrote {args.out}")
    print(f"wrote {args.zip}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
