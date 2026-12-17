#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "$0")"

# Use the same config directory as the systemd user manager (see %E in the unit).
config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
if [[ "$config_home" != /* ]]; then
    config_home="$HOME/.config"
fi
unit_dir="$config_home/systemd/user"
cargo_root="$HOME/.cargo"
config="$config_home/rpanel.yaml"
unit="$unit_dir/rpanel.service"

if [[ ! -r "$config" ]]; then
    printf 'No readable config at %s. Copy your existing config (or rpanel.example.yaml) there before installing.\n' "$config" >&2
    exit 1
fi

cargo install --locked --path . --root "$cargo_root"
mkdir -p -- "$unit_dir"
cp -- ./rpanel.service "$unit"
sudo setcap 'CAP_NET_BIND_SERVICE+ep' "$cargo_root/bin/rpanel"
systemctl --user daemon-reload
active_unit=$(systemctl --user show --property=FragmentPath --value rpanel.service)
if [[ ! -f "$active_unit" || ! "$unit" -ef "$active_unit" ]]; then
    printf 'The systemd user manager did not load %s. Check that it uses the same XDG_CONFIG_HOME as this shell.\n' "$unit" >&2
    exit 1
fi
systemctl --user enable rpanel.service
systemctl --user restart rpanel.service
