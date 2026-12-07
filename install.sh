#!/usr/bin/env bash
# Install the unified OpenCode config bundle into ~/.config/opencode.
#
# Hostname-aware: the same files work on the GPU box (deserts.mwaaa.fr,
# direct 127.0.0.1:8080) and on remote clients (SSH tunnel 127.0.0.1:18080).
# The host-setup plugin picks the active provider at startup and fetches the
# bearer key when missing; nothing here touches secrets.
#
# Usage: ./install.sh
set -euo pipefail

SRC="$(cd "$(dirname "$0")/client/opencode" && pwd)"
DEST="${HOME}/.config/opencode"
STAMP="$(date +%Y%m%d-%H%M%S)"
BK="/tmp/opencode/backup-$STAMP"

mkdir -p "$DEST" "$DEST/agents" "$DEST/plugins"

# Full backup of the current config dir before touching anything.
if [ -d "$DEST" ] && [ -n "$(ls -A "$DEST" 2>/dev/null)" ]; then
  mkdir -p "$BK"
  cp -a "$DEST/." "$BK/"
  echo "backed up $DEST -> $BK"
fi

cp "$SRC/opencode.json" "$DEST/opencode.json"
cp "$SRC/dcp.jsonc" "$DEST/dcp.jsonc"

for f in "$SRC"/agents/*.md; do
  cp "$f" "$DEST/agents/$(basename "$f")"
done

for f in "$SRC"/plugins/*.ts; do
  cp "$f" "$DEST/plugins/$(basename "$f")"
done

echo "installed unified config into $DEST"
echo "note: the bearer key (~/.config/opencode/local.key) is fetched by the"
echo "      host-setup plugin at startup if missing (repo copy or scp)."
echo "restart the service to apply: opencode service restart"