#!/usr/bin/env bash
set -euxo pipefail
cd "$(dirname "$0")"

cargo install --path .

mkdir -p "$HOME/.config/"
install -Dm644 ./mmux.toml "$HOME/.config/"

mkdir -p "$HOME/.config/systemd/user"
install -Dm644 ./mmux.service "$HOME/.config/systemd/user/mmux.service"
systemctl --user daemon-reload
systemctl --user enable mmux.service
systemctl --user restart mmux.service
