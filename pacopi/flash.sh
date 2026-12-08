#!/usr/bin/env bash
# cargo runner: turn the built ELF into a UF2 and drop it on a mounted RP2350
# bootloader volume. Put the board in BOOTSEL mode first (hold BOOTSEL while
# plugging in) and it will appear as a mass-storage device named RP2350.
set -euo pipefail

ELF="${1:?usage: flash.sh <path-to-elf>}"
# cargo names the binary without an extension (…/release/pacopi), so strip a
# trailing .elf if present and ask picotool to treat the input as ELF.
UF2="${ELF%.elf}.uf2"

# picotool derives the UF2 family ID and boot metadata from the image itself,
# which is why it is used instead of elf2uf2-rs (that only knows RP2040).
picotool uf2 convert --quiet -t elf "$ELF" "$UF2"
echo "wrote ${UF2#"$PWD"/}"

for dir in "/media/${USER}/RP2350" "/run/media/${USER}/RP2350" "/mnt/RP2350"; do
    if [ -d "$dir" ]; then
        cp "$UF2" "$dir/"
        sync
        echo "flashed -> $dir"
        exit 0
    fi
done

echo "No mounted RP2350 volume found."
echo "Hold BOOTSEL while plugging the board in, then copy:"
echo "  cp ${UF2#"$PWD"/} /media/\$USER/RP2350/"
