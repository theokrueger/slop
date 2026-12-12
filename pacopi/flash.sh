#!/usr/bin/env bash
# cargo runner: turn the built ELF into a UF2 and drop it on a mounted RP2350
# bootloader volume. Put the board in BOOTSEL mode first (hold BOOTSEL while
# plugging in) and it will appear as a mass-storage device named RP2350.
set -euo pipefail

if (( $# < 1 || $# > 2 )) || [[ $# == 2 && $2 != --uf2-only ]]; then
    echo "usage: flash.sh <path-to-elf> [--uf2-only]" >&2
    exit 2
fi
ELF="$1"
# cargo names the binary without an extension (…/release/pacopi), so strip a
# trailing .elf if present and ask picotool to treat the input as ELF.
UF2="${ELF%.elf}.uf2"

# picotool derives the UF2 family ID and boot metadata from the image itself,
# which is why it is used instead of elf2uf2-rs (that only knows RP2040).
picotool uf2 convert --quiet -t elf "$ELF" "$UF2"
echo "wrote ${UF2#"$PWD"/}"

[[ ${2:-} == --uf2-only ]] && exit 0

user="${USER:-$(id -un)}"
start_dir="$PWD"
[[ "$UF2" == /* ]] || UF2="$PWD/$UF2"
for dir in "/media/$user/RP2350" "/run/media/$user/RP2350" "/mnt/RP2350"; do
    # Pin the mounted filesystem via cwd so a removal cannot redirect the
    # copy into a stale mountpoint directory. Check the stock BOOTSEL ID, too.
    cd -- "$dir" 2>/dev/null || continue
    if mountpoint -q -- . && [[ -f INFO_UF2.TXT ]] \
        && grep -qxE $'Board-ID: RP2350\r?' INFO_UF2.TXT; then
        cp -- "$UF2" .
        sync
        echo "flashed -> $dir"
        exit 0
    fi
    cd -- "$start_dir"
done

{
    echo "No mounted RP2350 BOOTSEL volume found; nothing flashed."
    echo "Hold BOOTSEL while plugging the board in, then copy:"
    printf '  cp %q %q\n' "$UF2" "/media/$user/RP2350/"
} >&2
exit 1
