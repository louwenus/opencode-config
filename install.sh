#!/usr/bin/env bash
# OpenCode client + local-llm installer.
#
# Client part: install the unified config locally, fetch the bearer key from
# the GPU box, set up the local approval broker (native local dialogs instead
# of laggy ssh -X), and sync the same OpenCode config to the llm account on
# the server (the "on-server" setup). SSH tunnel settings are still installed.
#
# Local-llm part (enabled by default on clients, or --local-llm): create the
# local `llm` service account if missing and configure OpenCode for it. This is
# a machine-level change; the script warns and prints the cleanup command.
#
# The privileged, one-time server setup (wrapper, broker, sudo policy,
# /run/opencode) is deliberately NOT automated here. See server/README.md and
# run server/install-server.sh once as your normal user. That script builds the
# Rust programs and installs Rust (or rustup) if needed.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
SRC="$SCRIPT_DIR/client/opencode"
SERVER="${LLM_SERVER:-deserts.mwaaa.fr}"
ME="$(id -un)"
DEST="${HOME}/.config/opencode"
STAMP="$(date +%Y%m%d-%H%M%S)"
BACKUP_ROOT="${TMPDIR:-/tmp}/opencode"
if ! { mkdir -p "$BACKUP_ROOT" && [ -w "$BACKUP_ROOT" ]; } 2>/dev/null; then
    BACKUP_ROOT="${TMPDIR:-/tmp}/opencode-$(id -u)"
    mkdir -p "$BACKUP_ROOT"
fi
BACKUP="$BACKUP_ROOT/backup-$STAMP"
LOCAL_LLM=auto
CONFIGURE_TMP=ask
LOCAL_BROKER=yes
SERVER_CONFIG=yes
DRY_RUN=0
ON_SERVER=0
LOCAL_BROKER_STATE="$HOME/.local/state/opencode"
LOCAL_BROKER_SOCKET="$LOCAL_BROKER_STATE/local-broker.sock"
LOCAL_BROKER_BIN="$HOME/.local/bin/opencode-local-broker"
LOCAL_GUI_BIN="$HOME/.local/bin/opencode-gui"
LOCAL_BROKER_ENSURE="$HOME/.local/bin/opencode-local-broker-ensure"
LOCAL_BROKER_TUNNEL="$HOME/.local/bin/opencode-local-broker-tunnel"
LOCAL_TUNNEL_DAEMON_BIN="$HOME/.local/bin/opencode-tunnel-daemon"
LOCAL_BROKER_CONF="$DEST/local-broker.conf"
REMOTE_SOCKET=""
REMOTE_SETUP=yes
SERVER_HOME=""

usage() {
    cat <<'EOF'
Usage: ./install.sh [options]

  --server HOST        GPU box (default: deserts.mwaaa.fr, or $LLM_SERVER)
  --local-llm          create/configure a local llm user + graphical broker
                       (default on a client machine, mirrors on-server setup)
  --no-local-llm       do not touch a local llm user
  --local-broker       install/start the local approval broker (default)
  --no-local-broker    do not install/start the local approval broker
  --server-config      sync config for llm on the server (default)
  --no-server-config   do not touch the llm config on the server
  --remote-setup       clone/sync repo on server and run ./install.sh
                       --no-local-llm there for this user (default from client)
  --no-remote-setup    do not touch the repo/config on the server as this user
  --configure-tmp      configure RAM-backed /tmp and zram/swap
  --no-tmp             leave /tmp alone (default: ask interactively)
  --dry-run            print what would run
  --help               this text
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --server) SERVER="${2:?--server needs a value}"; shift 2 ;;
        --server=*) SERVER="${1#*=}"; shift ;;
        --local-llm) LOCAL_LLM=yes; shift ;;
        --no-local-llm) LOCAL_LLM=no; shift ;;
        --local-broker) LOCAL_BROKER=yes; shift ;;
        --no-local-broker) LOCAL_BROKER=no; shift ;;
        --server-config) SERVER_CONFIG=yes; shift ;;
        --no-server-config) SERVER_CONFIG=no; shift ;;
        --remote-setup) REMOTE_SETUP=yes; shift ;;
        --no-remote-setup) REMOTE_SETUP=no; shift ;;
        --configure-tmp) CONFIGURE_TMP=yes; shift ;;
        --no-tmp) CONFIGURE_TMP=no; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        --help|-h) usage; exit 0 ;;
        *) echo "unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
done

if [ "$(id -u)" -eq 0 ]; then
    echo "run this as your normal user, not root (it uses sudo for the few root commands)" >&2
    exit 1
fi
if [ "${LLM_ON_SERVER:-0}" = "1" ]; then
    ON_SERVER=1
else
    _hn="$(hostname 2>/dev/null || true)"
    _hf="$(hostname -f 2>/dev/null || true)"
    if [ -n "$_hn" ] && [ "$_hn" = "$SERVER" ]; then
        ON_SERVER=1
    elif [ -n "$_hf" ] && [ "$_hf" != "localhost" ] && [ "$_hf" = "$SERVER" ]; then
        ON_SERVER=1
    fi
fi

LOG_FILE="${OPENCODE_INSTALL_LOG:-$SCRIPT_DIR/log}"
if ( : >>"$LOG_FILE" ) 2>/dev/null; then
    exec > >(tee "$LOG_FILE") 2>&1
fi

LLM_TMPDIR=""
cleanup_llm_tmpdir() {
    if [ -n "${LLM_TMPDIR:-}" ]; then
        rm -rf "$LLM_TMPDIR"
    fi
}
trap cleanup_llm_tmpdir EXIT


log() { printf '[install] %s\n' "$*"; }
warn() { printf '[install] WARNING: %s\n' "$*" >&2; }
run_root() {
    local why="$1"; shift
    log "root command: $*"
    log "  why: $why"
    if [ "$DRY_RUN" -eq 1 ]; then return 0; fi
    sudo "$@"
}
run_as_llm() {
    local why="$1"; shift
    local luid lgid
    luid="$(getent passwd llm 2>/dev/null | cut -d: -f3 || true)"
    lgid="$(getent passwd llm 2>/dev/null | cut -d: -f4 || true)"
    if have setpriv && [ -n "$luid" ] && [ -n "$lgid" ]; then
        run_root "$why" setpriv --reuid "$luid" --regid "$lgid" --init-groups -- "$@"
    else
        run_root "$why" runuser -u llm -- "$@"
    fi
}
have() { command -v "$1" >/dev/null 2>&1; }
ssh_srv() {
    ssh -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new "$SERVER" "$@"
}

ask_yes() {
    local prompt="$1"
    [ -t 0 ] || return 1
    local reply
    read -r -p "$prompt [y/N] " reply
    case "$reply" in [yY]|[yY][eE][sS]) return 0 ;; *) return 1 ;; esac
}

ask_yes_default() {
    local prompt="$1"
    [ -t 0 ] || return 1
    local reply
    read -r -p "$prompt [Y/n] " reply || reply=""
    case "$reply" in ""|[yY]|[yY][eE][sS]) return 0 ;; *) return 1 ;; esac
}

single_quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

ensure_agent_instructions() {
    local cfg="$1" doc="$2"
    if ! command -v python3 >/dev/null 2>&1; then
        warn "python3 not found; add $doc to the instructions array in $cfg manually"
        return 0
    fi
    python3 - "$cfg" "$doc" <<'PY'
import json, os, sys
cfg, doc = sys.argv[1], sys.argv[2]
try:
    with open(cfg, encoding="utf-8") as fh:
        data = json.load(fh)
except Exception:
    sys.exit(0)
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
    chmod 644 "$cfg"
}

# --- helper modules ------------------------------------------------------
# shellcheck source=server/install-lib/remote-setup.sh
. "$SCRIPT_DIR/server/install-lib/remote-setup.sh"
# shellcheck source=server/install-lib/local-broker.sh
. "$SCRIPT_DIR/server/install-lib/local-broker.sh"
# shellcheck source=server/install-lib/local-llm.sh
. "$SCRIPT_DIR/server/install-lib/local-llm.sh"
# shellcheck source=server/install-lib/tmp-setup.sh
. "$SCRIPT_DIR/server/install-lib/tmp-setup.sh"
# shellcheck source=server/install-lib/base-packages.sh
. "$SCRIPT_DIR/server/install-lib/base-packages.sh"

# --- 0. base packages ----------------------------------------------------
ensure_base_packages

# --- 1. local OpenCode config -------------------------------------------
log "installing OpenCode config into $DEST (backup: $BACKUP)"
if [ -d "$DEST" ] && [ -n "$(ls -A "$DEST" 2>/dev/null)" ]; then
    mkdir -p "$BACKUP"
    cp -a "$DEST/." "$BACKUP/"
    log "backed up existing config -> $BACKUP"
fi
mkdir -p "$DEST/agents" "$DEST/plugins" "$DEST/docs"
cp "$SRC/opencode.json" "$DEST/opencode.json"
cp "$SRC/dcp.jsonc" "$DEST/dcp.jsonc"

for f in "$SRC"/agents/*.md; do
    cp "$f" "$DEST/agents/$(basename "$f")"
done
for f in "$DEST"/agents/*.md; do
    [ -e "$f" ] || continue
    base="$(basename "$f")"
    if [ ! -e "$SRC/agents/$base" ]; then
        rm -f "$f"
        log "removed stale agent file: agents/$base"
    fi
done
for f in "$SRC"/plugins/*.ts; do
    cp "$f" "$DEST/plugins/$(basename "$f")"
done
for f in "$SRC"/docs/*; do
    [ -e "$f" ] || continue
    cp "$f" "$DEST/docs/$(basename "$f")"
    if [ -x "$f" ]; then chmod 755 "$DEST/docs/$(basename "$f")"; else chmod 644 "$DEST/docs/$(basename "$f")"; fi
done
for f in "$DEST"/docs/*; do
    [ -e "$f" ] || continue
    base="$(basename "$f")"
    if [ ! -e "$SRC/docs/$base" ]; then
        rm -f "$f"
        log "removed stale doc: docs/$base"
    fi
done
ensure_agent_instructions "$DEST/opencode.json" "$DEST/docs/AGENT_RULES.md"
printf '%s\n' "$SCRIPT_DIR" >"$DEST/repo.path"
chmod 644 "$DEST/repo.path"

# --- 2. bearer key -------------------------------------------------------
KEY="$DEST/local.key"
if [ ! -f "$KEY" ]; then
    REPO_KEY="$SCRIPT_DIR/secrets/local.key"
    if [ -f "$REPO_KEY" ]; then
        cp "$REPO_KEY" "$KEY"; chmod 600 "$KEY"
        log "bearer key: copied from repo secrets/local.key"
    elif have ssh; then
        log "fetching bearer key from $SERVER (as $ME, via sudo -u llm)"
        if ssh -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new \
            "$SERVER" 'sudo -u llm cat /home/llm/.config/opencode/local.key' >"$KEY.tmp" 2>/dev/null; then
            chmod 600 "$KEY.tmp"; mv "$KEY.tmp" "$KEY"
            log "bearer key: fetched from $SERVER"
        else
            rm -f "$KEY.tmp"
            warn "could not fetch the bearer key; model requests will 401 until it is added"
        fi
    fi
fi

# --- 3. SSH config -------------------------------------------------------
SSH_DIR="$HOME/.ssh"
mkdir -p "$SSH_DIR"; chmod 700 "$SSH_DIR"
touch "$SSH_DIR/config"; chmod 600 "$SSH_DIR/config"
ensure_ssh_host_config
ensure_ssh_known_host

# --- 4. local approval broker -------------------------------------------
setup_local_broker

# --- 5. server readiness + on-server config -----------------------------
SERVER_OK=0
SERVER_LLM_GROUP=0
if [ "$ON_SERVER" -eq 1 ]; then
    if [ -x /usr/local/bin/opencode ] && [ -x /usr/local/lib/opencode/broker ] && [ -d /run/opencode ]; then
        SERVER_OK=1
    else
        warn "the one-time server setup is not complete on this host."
        warn "Run as your normal user: ./server/install-server.sh   (see server/README.md)"
    fi
    if id -nG | tr ' ' '\n' | grep -cx llm >/dev/null; then
        SERVER_LLM_GROUP=1
        log "$ME is in group llm on this host"
    else
        warn "$ME is not in group llm on this host; on-server config sync needs it"
    fi
else
    if have ssh && ssh_srv 'test -x /usr/local/bin/opencode && test -x /usr/local/lib/opencode/broker && test -d /run/opencode' >/dev/null 2>&1; then
        SERVER_OK=1
    else
        warn "the $SERVER one-time server setup is not complete."
        warn "A user in group llm on $SERVER must run: ./server/install-server.sh   (see server/README.md)"
    fi
    if have ssh && [ "$(ssh_srv 'id -nG' 2>/dev/null | tr ' ' '\n' | grep -cx llm)" -gt 0 ]; then
        SERVER_LLM_GROUP=1
        log "$ME is in group llm on $SERVER"
    else
        warn "$ME is not in group llm on $SERVER; ask the admin to run: sudo usermod -aG llm $ME"
    fi
fi

if [ "$LOCAL_BROKER" = yes ] && [ -n "$REMOTE_SOCKET" ]; then
    remote_state_dir="$(dirname "$REMOTE_SOCKET")"
    remote_state_cmd="mkdir -p $(single_quote "$remote_state_dir") && chmod 700 $(single_quote "$remote_state_dir")"
    if [ "$DRY_RUN" -eq 1 ]; then
        log "dry-run: would ensure $remote_state_dir on $SERVER"
    elif [ "$ON_SERVER" -eq 1 ]; then
        mkdir -p "$remote_state_dir"; chmod 700 "$remote_state_dir"
    elif have ssh; then
        if ssh_srv "$remote_state_cmd" >/dev/null 2>&1; then
            log "ensured remote approval socket directory $remote_state_dir on $SERVER"
        else
            warn "could not create $remote_state_dir on $SERVER (the local broker reverse forward may fail)"
        fi
    fi
fi

REMOTE_INSTALL_DONE=0
if [ "$REMOTE_SETUP" = yes ] && [ "$ON_SERVER" -eq 0 ]; then
    if setup_remote_user_config; then
        REMOTE_INSTALL_DONE=1
    fi
fi

if [ "$SERVER_CONFIG" = yes ]; then
    if [ "$ON_SERVER" -eq 1 ]; then
        if [ "$DRY_RUN" -eq 1 ]; then
            log "dry-run: would install the OpenCode config for llm on this host"
        elif bash "$SCRIPT_DIR/server/install-llm-config.sh" --source "$SRC" --stamp "$STAMP"; then
            log "on-server llm OpenCode config updated on this host"
        else
            warn "could not install the OpenCode config for the llm account on this host"
        fi
    elif [ "$REMOTE_INSTALL_DONE" -eq 1 ]; then
        if [ "$SERVER_LLM_GROUP" -eq 1 ]; then
            log "on-server llm config updated by remote install.sh on $SERVER"
        else
            warn "remote per-user setup ran on $SERVER, but llm config sync needs $ME in group llm there"
        fi
    elif [ "$SERVER_LLM_GROUP" -eq 1 ]; then
        if [ "$DRY_RUN" -eq 1 ]; then
            log "dry-run: would sync the OpenCode config to the llm account on $SERVER"
        else
            log "installing OpenCode config for the llm account on $SERVER"
            remote_sync_cmd='set -eu; tmp=$(mktemp -d /tmp/opencode-sync.XXXXXX); trap '\''rm -rf "$tmp"'\'' EXIT; tar -C "$tmp" -xf -; chmod -R a+rX "$tmp"; bash "$tmp/server/install-llm-config.sh" --source "$tmp/client/opencode" --stamp '"$(single_quote "$STAMP")"
            if tar -C "$SCRIPT_DIR" -cf - \
                client/opencode \
                server/install-llm-config.sh |
                ssh_srv "$remote_sync_cmd"; then
                log "on-server llm OpenCode config updated on $SERVER"
            else
                warn "could not sync the OpenCode config to the llm account on $SERVER"
            fi
        fi
    else
        warn "skipping on-server config sync: $ME is not in group llm on $SERVER"
    fi
else
    log "on-server llm config sync skipped"
fi

if [ "$LOCAL_BROKER" = yes ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        log "dry-run: would start the local approval broker"
    elif [ -x "$LOCAL_BROKER_ENSURE" ]; then
        stop_local_broker
        log "starting local approval broker / reverse socket forward (if a local display is present)"
        "$LOCAL_BROKER_ENSURE" || true
    fi
fi

# --- 6. visual-prompt detection -----------------------------------------
if [ "$LOCAL_BROKER" = yes ] && [ -x "$LOCAL_BROKER_BIN" ]; then
    if [ -n "${DISPLAY:-}" ] || [ -n "${WAYLAND_DISPLAY:-}" ]; then
        log "local approval broker installed; dialogs appear locally (no ssh -X needed)"
    else
        warn "no local DISPLAY/WAYLAND_DISPLAY here; the local broker starts from a graphical ssh session, otherwise approvals fall back to the server TTY"
    fi
else
    if [ -n "${DISPLAY:-}" ] || [ -n "${WAYLAND_DISPLAY:-}" ]; then
        log "display detected; the broker can use a visual prompt"
    else
        warn "no DISPLAY/WAYLAND_DISPLAY here. Reconnect with 'ssh -X'/'ssh -Y'"
        warn "for visual sudo prompts; otherwise the broker falls back to the TTY."
    fi
fi

# --- 7. optional local llm user -----------------------------------------
case "$LOCAL_LLM" in
    yes) setup_local_llm ;;
    auto)
        if [ "$ON_SERVER" -eq 1 ]; then
            log "on-server setup: local llm mirror not needed (managed by server/install-server.sh)"
        else
            log "local setup mirrors on-server setup: creating/configuring local llm user and graphical broker"
            setup_local_llm
        fi
        ;;
    no) log "local llm user left alone" ;;
esac

install_local_git_hooks
if [ "$ON_SERVER" -eq 0 ] && [ "$DRY_RUN" -eq 0 ] && [ -x "$SCRIPT_DIR/server/sync-local-config.sh" ]; then
    bash "$SCRIPT_DIR/server/sync-local-config.sh" --quiet || warn "initial local config sync failed; continuing"
fi

# --- 8. optional RAM-backed /tmp ----------------------------------------
case "$CONFIGURE_TMP" in
    yes) configure_tmp_ram ;;
    ask)
        if [ -t 0 ] && ask_yes "Make /tmp RAM-backed with disk spill (zram/swap)?"; then
            configure_tmp_ram
        else
            log "/tmp left alone (use --configure-tmp to enable)"
        fi
        ;;
    no) log "/tmp left alone" ;;
esac

# --- 9. summary ---------------------------------------------------------
echo
log "installed config into $DEST"
if [ "$LOCAL_BROKER" = yes ]; then
    log "local approval broker: $LOCAL_BROKER_BIN (socket forward: $SERVER:$REMOTE_SOCKET)"
    log "native approval/password dialog: $LOCAL_GUI_BIN"
fi
if [ "$SERVER_CONFIG" = yes ] && [ "$SERVER_LLM_GROUP" -eq 1 ]; then
    log "on-server llm config: installed for llm on $SERVER"
fi
log "restart OpenCode if needed: opencode service restart"
log "full install log: $LOG_FILE"
if [ "$SERVER_OK" -eq 0 ]; then
    log "next: have a user in group llm run server/install-server.sh on $SERVER (once)"
fi
