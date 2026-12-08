#!/usr/bin/env bash
# Install the unified OpenCode config bundle into ~/.config/opencode.
#
# Hostname-aware: the same static files work on the GPU box (deserts.mwaaa.fr,
# direct 127.0.0.1:8080) and on remote clients (the llm-tunnel plugin binds
# 127.0.0.1:8080 -> deserts 127.0.0.1:8080 over SSH). The config only ever
# references the "local" provider @ 127.0.0.1:8080. This script also fetches
# the bearer key when missing (the config reads it at parse time, so it must
# exist before OpenCode starts).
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

# Remove stale agent files that are not part of the bundle (e.g. an old
# "local" agent left over from a previous config). The full backup above
# keeps them recoverable.
for f in "$DEST"/agents/*.md; do
  [ -e "$f" ] || continue
  base="$(basename "$f")"
  if [ ! -e "$SRC/agents/$base" ]; then
    rm -f "$f"
    echo "removed stale agent file: agents/$base"
  fi
done

for f in "$SRC"/plugins/*.ts; do
  cp "$f" "$DEST/plugins/$(basename "$f")"
done

# Ensure the bearer key exists BEFORE any OpenCode start: opencode.json reads
# it via {file:...} at parse time, so it must be in place before the service
# starts. Best-effort — a missing key only causes 401s, never a crash.
KEY="$DEST/local.key"
if [ ! -f "$KEY" ]; then
  REPO_KEY="$(cd "$(dirname "$0")" && pwd)/secrets/local.key"
  if [ -f "$REPO_KEY" ]; then
    cp "$REPO_KEY" "$KEY"
    chmod 600 "$KEY"
    echo "bearer key: copied from repo secrets/local.key"
  elif command -v scp >/dev/null 2>&1; then
    if scp -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new \
      "deserts.mwaaa.fr:.config/opencode/local.key" "$KEY.tmp"; then
      chmod 600 "$KEY.tmp"
      mv "$KEY.tmp" "$KEY"
      echo "bearer key: fetched from deserts.mwaaa.fr via scp"
    fi
    rm -f "$KEY.tmp"
  fi
fi
if [ ! -f "$KEY" ]; then
  echo "warning: bearer key $KEY is missing; model requests will 401 until it is added"
fi

echo "installed unified config into $DEST"
echo "restart the service to apply: opencode service restart"