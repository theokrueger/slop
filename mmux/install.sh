#!/usr/bin/env bash
set -euxo pipefail
cd "$(dirname "$0")"

cargo install --locked --path .

mkdir -p "$HOME/.config/"
if [ ! -e "$HOME/.config/mmux.toml" ]; then
  install -Dm644 ./mmux.toml "$HOME/.config/mmux.toml"
fi

mkdir -p "$HOME/.config/systemd/user"
install -Dm644 ./mmux.service "$HOME/.config/systemd/user/mmux.service"
systemctl --user daemon-reload
systemctl --user enable mmux.service
systemctl --user restart mmux.service
