#!/usr/bin/env bash
set -euxo pipefail
cd "$(dirname "$0")"

cargo install --path .
mkdir -p "$HOME/.config/systemd/user"
install -Dm644 ./mmux.service "$HOME/.config/systemd/user/mmux.service"
systemctl --user daemon-reload
systemctl --user enable mmux.service
systemctl --user restart mmux.service

cat <<'MSG'

mmux is running as a user service.

To connect:              mmux
To follow daemon logs:   journalctl --user -u mmux -f
To survive logout:       loginctl enable-linger "$USER"
MSG
