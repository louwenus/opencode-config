#!/usr/bin/env bash
# Install the unified OpenCode config into the llm service account's home on
# this machine (the "on-server" half of the config install).
#
# Runs as a normal user in group llm; uses `sudo -n -u llm` for the llm-owned
# files. Preserves llm's local.key and other untracked per-host files.
# Called by client `install.sh` (streamed over SSH) and can be run directly
# on the server:
#   ./server/install-llm-config.sh --source client/opencode
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
SOURCE=""
STAMP="$(date +%Y%m%d-%H%M%S)"
LLM_USER="${LLM_SERVICE_USER:-llm}"
BACKUP=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --source) SOURCE="${2:?--source needs a value}"; shift 2 ;;
        --source=*) SOURCE="${1#*=}"; shift ;;
        --stamp) STAMP="${2:?--stamp needs a value}"; shift 2 ;;
        --stamp=*) STAMP="${1#*=}"; shift ;;
        --user) LLM_USER="${2:?--user needs a value}"; shift 2 ;;
        --user=*) LLM_USER="${1#*=}"; shift ;;
        -h|--help)
            sed -n '2,14p' "$0"
            exit 0
            ;;
        *)
            echo "install-llm-config: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

log() { printf '[llm-config] %s\n' "$*"; }
warn() { printf '[llm-config] WARNING: %s\n' "$*" >&2; }

if [ -z "$SOURCE" ] || [ ! -d "$SOURCE" ]; then
    echo "install-llm-config: --source DIR is required (and must exist)" >&2
    exit 2
fi

STAGE=""
cleanup_stage() {
    if [ -n "${STAGE:-}" ]; then
        rm -rf "$STAGE"
    fi
}
trap cleanup_stage EXIT

if [ "$(id -un)" = "$LLM_USER" ]; then
    as_llm() { "$@"; }
else
    if ! sudo -n -u "$LLM_USER" true 2>/dev/null; then
        echo "install-llm-config: cannot run as $LLM_USER without a password (missing sudoers rule or group membership?)" >&2
        exit 1
    fi
    as_llm() { sudo -n -u "$LLM_USER" "$@"; }
fi

LLM_HOME="$(getent passwd "$LLM_USER" | cut -d: -f6)"
if [ -z "$LLM_HOME" ] || [ ! -d "$LLM_HOME" ]; then
    echo "install-llm-config: cannot determine home for $LLM_USER" >&2
    exit 1
fi
DEST="$LLM_HOME/.config/opencode"

# Stage the source under a world-traversable temp directory: the llm account
# often cannot read the caller's home (e.g. /home/mwa is 0700), and `sudo -u
# llm` reads from here.
STAGE="$(mktemp -d "${TMPDIR:-/tmp}/opencode-llm-src-$STAMP.XXXXXX")"
chmod 0755 "$STAGE"
cp -a "$SOURCE/." "$STAGE/"
rm -f "$STAGE/local.key" "$STAGE"/*.key 2>/dev/null || true
chmod -R a+rX "$STAGE"
SOURCE="$STAGE"

log "installing OpenCode config into $DEST"
if [ -d "$DEST" ] && [ -n "$(ls -A "$DEST" 2>/dev/null)" ]; then
    BACKUP="$(as_llm mktemp -d "${TMPDIR:-/tmp}/opencode-backup-server-$STAMP.XXXXXX")"
    as_llm cp -a "$DEST/." "$BACKUP/"
    log "backed up existing llm config -> $BACKUP"
fi

as_llm mkdir -p "$DEST/agents" "$DEST/plugins" "$DEST/docs"
as_llm cp "$SOURCE/opencode.json" "$DEST/opencode.json"
as_llm cp "$SOURCE/dcp.jsonc" "$DEST/dcp.jsonc"

for f in "$SOURCE"/agents/*.md; do
    [ -e "$f" ] || continue
    as_llm cp "$f" "$DEST/agents/$(basename "$f")"
done
for f in "$DEST"/agents/*.md; do
    [ -e "$f" ] || continue
    base="$(basename "$f")"
    if [ ! -e "$SOURCE/agents/$base" ]; then
        as_llm rm -f "$f"
        log "removed stale llm agent file: agents/$base"
    fi
done
for f in "$SOURCE"/plugins/*.ts; do
    [ -e "$f" ] || continue
    as_llm cp "$f" "$DEST/plugins/$(basename "$f")"
done
for f in "$SOURCE"/docs/*; do
    [ -e "$f" ] || continue
    as_llm cp "$f" "$DEST/docs/$(basename "$f")"
    if [ -x "$f" ]; then as_llm chmod 755 "$DEST/docs/$(basename "$f")"; else as_llm chmod 644 "$DEST/docs/$(basename "$f")"; fi
done
for f in "$DEST"/docs/*; do
    [ -e "$f" ] || continue
    base="$(basename "$f")"
    if [ ! -e "$SOURCE/docs/$base" ]; then
        as_llm rm -f "$f"
        log "removed stale llm doc: docs/$base"
    fi
done

if ! as_llm test -f "$DEST/local.key"; then
    warn "$DEST/local.key is missing; model requests will fail with 401 until it is added"
fi

as_llm chmod 755 "$DEST" "$DEST/agents" "$DEST/plugins" "$DEST/docs"
as_llm chmod 644 "$DEST/opencode.json" "$DEST/dcp.jsonc"
for f in "$DEST"/agents/*.md "$DEST"/plugins/*.ts; do
    [ -e "$f" ] && as_llm chmod 644 "$f"
done
if as_llm test -f "$DEST/docs/AGENT_RULES.md"; then
    if command -v python3 >/dev/null 2>&1; then
        if as_llm python3 - "$DEST/opencode.json" "$DEST/docs/AGENT_RULES.md" <<'PY'
import json, os, sys
cfg, doc = sys.argv[1], sys.argv[2]
with open(cfg, encoding="utf-8") as fh:
    data = json.load(fh)
instructions = data.get("instructions")
if not isinstance(instructions, list):
    instructions = []
def is_old_launcher(path):
    return isinstance(path, str) and (path == "launcher.md" or path.endswith("/launcher.md"))
cleaned = []
for path in instructions:
    if is_old_launcher(path) or path in cleaned:
        continue
    cleaned.append(path)
if doc not in cleaned:
    cleaned.append(doc)
data["instructions"] = cleaned
tmp = cfg + ".tmp"
with open(tmp, "w", encoding="utf-8") as fh:
    json.dump(data, fh, indent=2)
    fh.write("\n")
os.replace(tmp, cfg)
PY
        then
            log "referenced docs/AGENT_RULES.md from $DEST/opencode.json"
        else
            warn "could not patch docs instructions in $DEST/opencode.json"
        fi
        as_llm chmod 644 "$DEST/opencode.json"
    else
        warn "python3 not found; add $DEST/docs/AGENT_RULES.md to the instructions array manually"
    fi
else
    warn "$DEST/docs/AGENT_RULES.md not found; agent instructions were not added"
fi

# Keep old launcher instructions out of the installed config after the refactor.
if as_llm test -f "$DEST/launcher.md"; then
    as_llm rm -f "$DEST/launcher.md"
    log "removed stale llm launcher.md; use docs/sudo.md"
fi

log "llm OpenCode config installed on $(hostname -s)"
