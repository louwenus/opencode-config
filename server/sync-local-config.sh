#!/usr/bin/env bash
# Sync installed OpenCode configs from this repo checkout (for git hooks and
# manual use). Updates:
#   - current user's ~/.config/opencode
#   - local llm account config (~llm/.config/opencode) if accessible via sudo -n
#   - a local llm-readable repo snapshot at ~llm/remote (so the config-update
#     plugin can auto-sync/warn there too)
#
# Per-host files (local.key, service.json, launcher.md, local-broker.conf,
# llm-tunnel.json, repo.path and instructions in opencode.json) are preserved.
set -euo pipefail

HERE="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$HERE/client/opencode"
STAMP="$(date +%Y%m%d-%H%M%S)"
QUIET=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --quiet) QUIET=1; shift ;;
        -h|--help)
            sed -n '2,13p' "$0"
            exit 0
            ;;
        *) echo "sync-local-config: unknown argument: $1" >&2; exit 2 ;;
    esac
done

log() {
    [ "$QUIET" -eq 1 ] || printf '[sync-config] %s\n' "$*"
}
warn() { printf '[sync-config] WARNING: %s\n' "$*" >&2; }

if [ ! -d "$SRC" ] || [ ! -f "$SRC/opencode.json" ]; then
    echo "sync-local-config: repo bundle not found at $SRC" >&2
    exit 1
fi

sync_bundle_to_dir() {
    local dest="$1"
    mkdir -p "$dest" "$dest/agents" "$dest/plugins"

    local old_cfg=""
    if [ -f "$dest/opencode.json" ]; then
        old_cfg="$(mktemp)"
        cp "$dest/opencode.json" "$old_cfg"
    fi

    local rel f base
    for rel in opencode.json dcp.jsonc; do
        [ -f "$SRC/$rel" ] || continue
        if [ ! -f "$dest/$rel" ] || ! cmp -s "$SRC/$rel" "$dest/$rel"; then
            cp "$SRC/$rel" "$dest/$rel"
            chmod 644 "$dest/$rel"
        fi
    done

    # Preserve per-host instructions (e.g. llm launcher.md) from the old config.
    if [ -n "$old_cfg" ] && [ -f "$dest/opencode.json" ] && command -v python3 >/dev/null 2>&1; then
        python3 - "$dest/opencode.json" "$old_cfg" <<'PY'
import json, os, sys
cfg, old = sys.argv[1], sys.argv[2]
try:
    with open(cfg, encoding="utf-8") as fh:
        new = json.load(fh)
    with open(old, encoding="utf-8") as fh:
        prev = json.load(fh)
    prev_instr = prev.get("instructions")
    if isinstance(prev_instr, list) and prev_instr:
        new_instr = new.get("instructions")
        if not isinstance(new_instr, list):
            new["instructions"] = prev_instr
        else:
            new["instructions"] = list(dict.fromkeys([*new_instr, *prev_instr]))
    tmp = cfg + ".tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(new, fh, indent=2)
        fh.write("\n")
    os.replace(tmp, cfg)
except Exception:
    pass
PY
        chmod 644 "$dest/opencode.json"
    fi
    [ -n "$old_cfg" ] && rm -f "$old_cfg"

    for f in "$SRC"/agents/*.md; do
        [ -e "$f" ] || continue
        base="$(basename "$f")"
        if [ ! -f "$dest/agents/$base" ] || ! cmp -s "$f" "$dest/agents/$base"; then
            cp "$f" "$dest/agents/$base"
            chmod 644 "$dest/agents/$base"
        fi
    done
    for f in "$dest"/agents/*.md; do
        [ -e "$f" ] || continue
        base="$(basename "$f")"
        if [ ! -e "$SRC/agents/$base" ]; then
            rm -f "$f"
            log "removed stale agent: $base"
        fi
    done
    for f in "$SRC"/plugins/*.ts; do
        [ -e "$f" ] || continue
        base="$(basename "$f")"
        if [ ! -f "$dest/plugins/$base" ] || ! cmp -s "$f" "$dest/plugins/$base"; then
            cp "$f" "$dest/plugins/$base"
            chmod 644 "$dest/plugins/$base"
        fi
    done

    printf '%s\n' "$HERE" >"$dest/repo.path"
    chmod 644 "$dest/repo.path"
    log "synced $dest from $SRC"
}

sync_bundle_to_dir "$HOME/.config/opencode"

if [ "$(id -un)" != "llm" ] && getent passwd llm >/dev/null 2>&1 && getent group llm >/dev/null 2>&1; then
    if id -nG | tr ' ' '\n' | grep -qx llm && sudo -n -u llm true 2>/dev/null; then
        LLM_HOME="$(getent passwd llm | cut -d: -f6)"
        if [ -n "$LLM_HOME" ]; then
            as_llm() { sudo -n -u llm "$@"; }
            LLM_REPO="$LLM_HOME/remote"
            src_real="$(readlink -f "$HERE" 2>/dev/null || printf '%s' "$HERE")"
            dst_real="$(readlink -f "$LLM_REPO" 2>/dev/null || printf '%s' "$LLM_REPO")"
            if [ "$src_real" != "$dst_real" ]; then
                if as_llm mkdir -p "$LLM_REPO" &&
                    tar -C "$HERE" \
                        --exclude='./.git/hooks' \
                        --exclude='./secrets' \
                        --exclude='./client/opencode/local.key' \
                        --exclude='./log' \
                        -cf - . |
                    as_llm tar -C "$LLM_REPO" -xf -; then
                    log "synced repo snapshot for llm to $LLM_REPO"
                else
                    warn "could not sync repo snapshot for llm to $LLM_REPO"
                fi
            fi
            if [ "$QUIET" -eq 1 ]; then
                bash "$HERE/server/install-llm-config.sh" --source "$SRC" --stamp "$STAMP" >/dev/null || \
                    warn "could not sync llm config"
            else
                bash "$HERE/server/install-llm-config.sh" --source "$SRC" --stamp "$STAMP" || \
                    warn "could not sync llm config"
            fi
        fi
    fi
fi
