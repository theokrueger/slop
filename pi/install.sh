#!/usr/bin/env bash
# Install this pi config into ~/.pi/agent.
# Override with PI_AGENT_DIR or PI_CODING_AGENT_DIR.
set -euo pipefail

src=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
dst=${PI_AGENT_DIR:-${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}}
files=(APPEND_SYSTEM.md SYSTEM.md settings.json mcp.json keybindings.json subagent-tiers.json)

mkdir -p -- "$dst"

for file in "${files[@]}"; do
  cp -p -- "$src/$file" "$dst/$file"
  printf 'installed %s\n' "$dst/$file"
done

if command -v rsync >/dev/null 2>&1; then
  rsync -a --delete -- "$src/extensions/" "$dst/extensions/"
else
  rm -rf -- "$dst/extensions"
  cp -a -- "$src/extensions" "$dst/extensions"
fi
printf 'installed %s\n' "$dst/extensions/"
