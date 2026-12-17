#!/usr/bin/env bash
# OpenCode client + local-llm installer.
#
# Client part: install the unified config locally, fetch the bearer key from
# the GPU box, set up the local approval broker (native local dialogs instead
# of laggy ssh -X), and sync the same OpenCode config to the llm account on
# the server (the "on-server" setup). SSH tunnel settings are still installed.
#
# Local-llm part (optional, --local-llm): create the local `llm` service
# account if missing and configure OpenCode for it. This is a machine-level
# change; the script warns and prints the cleanup command.
#
# The privileged, one-time server setup (wrapper, broker, sudo policy,
# /run/opencode) is deliberately NOT automated here. See server/README.md and
# run server/install-server.sh once as root. That script builds the Rust
# programs and installs Rust (or rustup) if needed.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
SRC="$SCRIPT_DIR/client/opencode"
SERVER="${LLM_SERVER:-deserts.mwaaa.fr}"
ME="$(id -un)"
DEST="${HOME}/.config/opencode"
STAMP="$(date +%Y%m%d-%H%M%S)"
BACKUP="/tmp/opencode/backup-$STAMP"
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
LOCAL_BROKER_CONF="$DEST/local-broker.conf"
REMOTE_SOCKET=""
REMOTE_SETUP=yes
SERVER_HOME=""
REMOTE_REPO=""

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
  --configure-tmp      configure RAM-backed /tmp (asks by default)
  --no-tmp             leave /tmp alone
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

install_pkg() {
    local why="$1"; shift
    if have pacman; then
        run_root "$why" pacman -S --needed --noconfirm "$@"
    elif have apt-get; then
        run_root "$why" apt-get install -y "$@"
    else
        warn "not Arch/pacman or apt: install manually: $* ($why)"
    fi
}

single_quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

detect_server_home() {
    if [ -n "$SERVER_HOME" ]; then return 0; fi
    if [ "$ON_SERVER" -eq 1 ]; then
        SERVER_HOME="$HOME"
        return 0
    fi
    if have ssh; then
        SERVER_HOME="$(ssh_srv 'printf %s "$HOME"' 2>/dev/null || true)"
    fi
    [ -n "$SERVER_HOME" ] || SERVER_HOME="/home/$ME"
}

setup_remote_user_config() {
    [ "$REMOTE_SETUP" = yes ] || { log "remote per-user setup skipped"; return 0; }
    [ "$ON_SERVER" -eq 0 ] || { log "on-server setup: remote-client bootstrap skipped"; return 0; }
    if [ "$DRY_RUN" -eq 1 ]; then
        log "dry-run: would clone/update the repo on $SERVER and run ./install.sh --no-local-llm there as $ME"
        return 0
    fi
    if ! have ssh; then
        warn "ssh is not available; cannot set up the repo/user config on $SERVER"
        return 1
    fi
    detect_server_home
    local remote_repo="${LLM_REMOTE_REPO:-$SERVER_HOME/remote}"
    REMOTE_REPO="$remote_repo"
    local origin=""
    origin="$(git -C "$SCRIPT_DIR" remote get-url origin 2>/dev/null || true)"
    [ -n "$origin" ] || origin="git@github.com:louwenus/opencode-config.git"

    log "preparing OpenCode repo on $SERVER:$remote_repo"
    local repo_q url_q bootstrap
    repo_q="$(single_quote "$remote_repo")"
    url_q="$(single_quote "$origin")"
    bootstrap="set -eu
repo=$repo_q
url=$url_q
if [ -d \"\$repo/.git\" ]; then
    if git -C \"\$repo\" pull --ff-only --quiet; then
        echo \"updated repo \$repo\"
    else
        echo \"warning: git pull failed in \$repo; continuing with local working-tree sync\" >&2
    fi
elif [ ! -e \"\$repo\" ]; then
    mkdir -p \"\$(dirname \"\$repo\")\"
    if git clone --quiet -- \"\$url\" \"\$repo\"; then
        echo \"cloned repo \$repo\"
    else
        echo \"warning: git clone failed; creating \$repo and syncing local working tree\" >&2
        mkdir -p \"\$repo\"
    fi
else
    mkdir -p \"\$repo\"
    echo \"warning: \$repo exists without .git; syncing local working tree\" >&2
fi"
    if ! ssh_srv "$bootstrap"; then
        warn "could not prepare $remote_repo on $SERVER"
        return 1
    fi
    if tar -C "$SCRIPT_DIR" \
        --exclude='./.git' \
        --exclude='./secrets' \
        --exclude='./server/rust/target' \
        --exclude='./client/opencode/local.key' \
        --exclude='./log' \
        -cf - . |
        ssh_srv "tar -C $repo_q -xf -"; then
        log "synced local repo working tree to $SERVER:$remote_repo"
    else
        warn "could not sync local repo working tree to $SERVER:$remote_repo"
        return 1
    fi

    local remote_args="--no-local-llm --no-tmp --server $(single_quote "$SERVER")"
    [ "$SERVER_CONFIG" = no ] && remote_args="$remote_args --no-server-config"
    [ "$LOCAL_BROKER" = no ] && remote_args="$remote_args --no-local-broker"
    local remote_cmd="cd $repo_q && LLM_ON_SERVER=1 bash ./install.sh $remote_args"
    log "running ./install.sh $remote_args on $SERVER as $ME"
    if ssh_srv "$remote_cmd"; then
        log "remote per-user setup complete on $SERVER ($remote_repo)"
        return 0
    fi
    warn "remote per-user setup failed on $SERVER"
    return 1
}

setup_local_broker() {
    [ "$LOCAL_BROKER" = yes ] || { log "local approval broker left alone"; return 0; }
    log "setting up local approval broker (native local dialogs for remote approvals)"
    if [ "$DRY_RUN" -eq 1 ]; then
        log "dry-run: would build/install $LOCAL_BROKER_BIN and configure the reverse approval socket"
        return 0
    fi
    mkdir -p "$HOME/.local/bin" "$LOCAL_BROKER_STATE"
    chmod 700 "$LOCAL_BROKER_STATE"

    local built="" built_gui=""
    local target_dir="${OPENCODE_LLM_TARGET_DIR:-$HOME/.cache/opencode-llm/target}"
    if have cargo && [ -f "$SCRIPT_DIR/server/rust/Cargo.toml" ]; then
        log "building local broker and native dialog helper (opencode-local-broker, opencode-gui)"
        if CARGO_TARGET_DIR="$target_dir" cargo build --release --quiet \
            --manifest-path "$SCRIPT_DIR/server/rust/Cargo.toml" \
            --bin opencode-local-broker --bin opencode-gui; then
            built="$target_dir/release/opencode-local-broker"
            built_gui="$target_dir/release/opencode-gui"
        else
            warn "cargo build of the local broker/GUI failed"
        fi
    fi
    local item name dst src dst_src
    for item in \
        "opencode-local-broker|$LOCAL_BROKER_BIN|/usr/local/lib/opencode/local-broker" \
        "opencode-gui|$LOCAL_GUI_BIN|/usr/local/lib/opencode/opencode-gui"; do
        IFS='|' read -r name dst dst_src <<<"$item"
        src=""
        [ "$name" = "opencode-local-broker" ] && src="$built"
        [ "$name" = "opencode-gui" ] && src="$built_gui"
        if [ -n "$src" ] && [ -x "$src" ]; then
            install -m 0755 "$src" "$dst"
            log "installed $dst"
        elif [ -x "$dst" ]; then
            log "keeping existing $dst"
        elif [ "$ON_SERVER" -eq 1 ] && [ -x "$dst_src" ]; then
            install -m 0755 "$dst_src" "$dst"
            log "installed $dst from $dst_src"
        elif have ssh; then
            log "trying to copy $name from $SERVER"
            if ssh_srv "cat $dst_src" >"$dst.tmp" 2>/dev/null && [ -s "$dst.tmp" ]; then
                chmod 0755 "$dst.tmp"
                mv "$dst.tmp" "$dst"
                log "installed $dst from $SERVER"
            else
                rm -f "$dst.tmp"
            fi
        fi
    done
    if [ ! -x "$LOCAL_BROKER_BIN" ]; then
        warn "no local broker binary available (cargo missing and no server copy); remote approvals will fall back to TTY/ssh -X"
    elif [ ! -x "$LOCAL_GUI_BIN" ]; then
        warn "no native dialog binary available; broker will fall back to zenity/yad/kdialog"
    fi

    detect_server_home
    REMOTE_SOCKET="$SERVER_HOME/.local/state/opencode/local-broker-remote.sock"

    local conf_tmp
    conf_tmp="$(mktemp "$DEST/local-broker.conf.XXXXXX")"
    cat >"$conf_tmp" <<EOF
LOCAL_BROKER_ENABLED=1
LOCAL_BROKER_HOST=$(single_quote "$SERVER")
LOCAL_BROKER_USER=$(single_quote "$ME")
LOCAL_BROKER_LOCAL_SOCKET=$(single_quote "$LOCAL_BROKER_SOCKET")
LOCAL_BROKER_REMOTE_SOCKET=$(single_quote "$REMOTE_SOCKET")
EOF
    chmod 0644 "$conf_tmp"
    mv "$conf_tmp" "$LOCAL_BROKER_CONF"

    local ensure_tmp tunnel_tmp
    ensure_tmp="$(mktemp "$LOCAL_BROKER_ENSURE.XXXXXX")"
    cat >"$ensure_tmp" <<'EOF'
#!/bin/sh
# Start the local approval broker and its reverse SSH socket forward if needed.
set -eu
umask 077
CONF="$HOME/.config/opencode/local-broker.conf"
[ -r "$CONF" ] || exit 0
. "$CONF"
[ "${LOCAL_BROKER_ENABLED:-0}" = "1" ] || exit 0
# Dialogs need a local graphical session; without one the distant broker
# falls back to its own TTY prompt.
if [ -z "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then exit 0; fi
STATE="$HOME/.local/state/opencode"
mkdir -p "$STATE"
chmod 700 "$STATE"
LOCK="$STATE/ensure.lock"
if ! mkdir "$LOCK" 2>/dev/null; then exit 0; fi
trap 'rmdir "$LOCK" 2>/dev/null || true' EXIT
BIN="$HOME/.local/bin/opencode-local-broker"
TUNNEL="$HOME/.local/bin/opencode-local-broker-tunnel"
PID_BROKER="$STATE/local-broker.pid"
PID_TUNNEL="$STATE/local-broker-tunnel.pid"
[ -x "$BIN" ] || exit 0
if [ ! -f "$PID_BROKER" ] || ! kill -0 "$(cat "$PID_BROKER" 2>/dev/null || printf 0)" 2>/dev/null; then
    rm -f "$PID_BROKER" "$LOCAL_BROKER_LOCAL_SOCKET"
    if command -v setsid >/dev/null 2>&1; then
        setsid "$BIN" --socket "$LOCAL_BROKER_LOCAL_SOCKET" --pid-file "$PID_BROKER" \
            --log "$STATE/local-broker.log" </dev/null >>"$STATE/local-broker.log" 2>&1 &
    else
        nohup "$BIN" --socket "$LOCAL_BROKER_LOCAL_SOCKET" --pid-file "$PID_BROKER" \
            --log "$STATE/local-broker.log" </dev/null >>"$STATE/local-broker.log" 2>&1 &
    fi
fi
if [ -x "$TUNNEL" ] && { [ ! -f "$PID_TUNNEL" ] || ! kill -0 "$(cat "$PID_TUNNEL" 2>/dev/null || printf 0)" 2>/dev/null; }; then
    rm -f "$PID_TUNNEL"
    if command -v setsid >/dev/null 2>&1; then
        setsid "$TUNNEL" </dev/null >>"$STATE/local-broker-tunnel.log" 2>&1 &
    else
        nohup "$TUNNEL" </dev/null >>"$STATE/local-broker-tunnel.log" 2>&1 &
    fi
fi
exit 0
EOF
    install -m 0755 "$ensure_tmp" "$LOCAL_BROKER_ENSURE"
    rm -f "$ensure_tmp"

    tunnel_tmp="$(mktemp "$LOCAL_BROKER_TUNNEL.XXXXXX")"
    cat >"$tunnel_tmp" <<'EOF'
#!/bin/sh
# Keep a reverse stream-local SSH forward alive so the distant broker can
# reach the local approval broker on this machine.
set -eu
umask 077
CONF="$HOME/.config/opencode/local-broker.conf"
[ -r "$CONF" ] || exit 0
. "$CONF"
[ "${LOCAL_BROKER_ENABLED:-0}" = "1" ] || exit 0
STATE="$HOME/.local/state/opencode"
mkdir -p "$STATE"
chmod 700 "$STATE"
PID="$STATE/local-broker-tunnel.pid"
printf '%s\n' "$$" >"$PID"
child=""
cleanup() {
    [ -n "${child:-}" ] && kill "$child" 2>/dev/null || true
    rm -f "$PID"
}
trap cleanup EXIT
trap 'cleanup; exit 0' INT TERM HUP
fails=0
log() { printf '%s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"; }
while :; do
    log "connecting reverse approval socket $LOCAL_BROKER_REMOTE_SOCKET -> $LOCAL_BROKER_LOCAL_SOCKET on $LOCAL_BROKER_HOST"
    set -- -N -T \
        -o BatchMode=yes \
        -o PermitLocalCommand=no \
        -o ExitOnForwardFailure=yes \
        -o StreamLocalBindUnlink=yes \
        -o ServerAliveInterval=15 \
        -o ServerAliveCountMax=3 \
        -o TCPKeepAlive=yes \
        -o ConnectTimeout=10 \
        -R "$LOCAL_BROKER_REMOTE_SOCKET:$LOCAL_BROKER_LOCAL_SOCKET"
    if [ -n "${LOCAL_BROKER_USER:-}" ]; then
        set -- "$@" -l "$LOCAL_BROKER_USER"
    fi
    set -- "$@" "$LOCAL_BROKER_HOST"
    ssh "$@" &
    child=$!
    if wait "$child"; then rc=0; else rc=$?; fi
    child=""
    if [ "$rc" -eq 0 ]; then
        log "ssh exited cleanly; retrying in 5 s"
        sleep 5
        continue
    fi
    if [ "$rc" -eq 255 ]; then
        fails=$((fails + 1))
        if [ "$fails" -ge 3 ]; then
            log "ssh failed 3 times; retrying in 15 s"
            fails=0
            sleep 15
            continue
        fi
    else
        fails=0
    fi
    log "ssh exited ($rc); retrying in 5 s"
    sleep 5
done
EOF
    install -m 0755 "$tunnel_tmp" "$LOCAL_BROKER_TUNNEL"
    rm -f "$tunnel_tmp"
    log "configured local broker socket forward: $LOCAL_BROKER_SOCKET <-> $SERVER:$REMOTE_SOCKET"
}

ensure_ssh_host_config() {
    local conf="$SSH_DIR/config"
    local directive
    local -a directives=()
    if [ "$LOCAL_BROKER" = yes ]; then
        directives+=("PermitLocalCommand yes")
        directives+=("LocalCommand $LOCAL_BROKER_ENSURE")
    fi

    local has_host=0
    if awk -v host="$SERVER" '
        /^[[:space:]]*[Hh][Oo][Ss][Tt][[:space:]]/ {
            for (i = 2; i <= NF; i++) if ($i == host) found = 1
        }
        /^[[:space:]]*[Hh][Oo][Ss][Tt][Nn][Aa][Mm][Ee][[:space:]]/ {
            if ($2 == host) found = 1
        }
        END { exit(found ? 0 : 1) }
    ' "$conf" 2>/dev/null; then
        has_host=1
    fi

    if [ "$has_host" -eq 0 ]; then
        {
            printf '\nHost %s\n' "$SERVER"
            printf '    HostName %s\n' "$SERVER"
            printf '    User %s\n' "$ME"
            printf '    ForwardAgent yes\n'
            printf '    ServerAliveInterval 30\n'
            printf '    ServerAliveCountMax 3\n'
            for directive in "${directives[@]}"; do
                printf '    %s\n' "$directive"
            done
        } >>"$conf"
        log "added $SERVER block to ~/.ssh/config"
        return 0
    fi

    if [ "${#directives[@]}" -eq 0 ]; then
        return 0
    fi
    local ensure_file tmp
    ensure_file="$(mktemp)"
    printf '%s\n' "${directives[@]}" >"$ensure_file"
    tmp="$(mktemp "$SSH_DIR/config.XXXXXX")"
    awk -v host="$SERVER" -v ensure="$ensure_file" '
        function emit_missing(   i) {
            for (i = 1; i <= n; i++) {
                if (!(keys[i] in seen)) print "    " directives[i]
            }
            delete seen
        }
        BEGIN {
            n = 0
            while ((getline line < ensure) > 0) {
                if (line == "") continue
                n++
                directives[n] = line
                key = line
                sub(/[[:space:]].*/, "", key)
                keys[n] = tolower(key)
            }
            close(ensure)
        }
        /^[[:space:]]*(Host|Match)[[:space:]]/ {
            if (in_block && matched) emit_missing()
            in_block = 1
            matched = 0
            delete seen
            if (tolower($1) == "host") {
                for (i = 2; i <= NF; i++) if ($i == host) matched = 1
            }
            print
            next
        }
        {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            split(line, parts, /[[:space:]=]+/)
            if (in_block && tolower(parts[1]) == "hostname" && parts[2] == host) {
                matched = 1
            }
            if (in_block && matched) {
                if (parts[1] != "") seen[tolower(parts[1])] = 1
            }
            print
            next
        }
        END { if (in_block && matched) emit_missing() }
    ' "$conf" >"$tmp"
    rm -f "$ensure_file"
    chmod 600 "$tmp"
    mv "$tmp" "$conf"
    log "updated $SERVER block in ~/.ssh/config"

    if [ "$LOCAL_BROKER" = yes ] && ! grep -qF "LocalCommand $LOCAL_BROKER_ENSURE" "$conf"; then
        warn "existing LocalCommand for $SERVER was kept; start $LOCAL_BROKER_ENSURE manually if approvals should be local"
    fi
}

stop_local_broker() {
    local pidfile pid label
    for label in tunnel broker; do
        pidfile="$LOCAL_BROKER_STATE/local-broker-$label.pid"
        [ "$label" = broker ] && pidfile="$LOCAL_BROKER_STATE/local-broker.pid"
        [ -f "$pidfile" ] || continue
        pid="$(cat "$pidfile" 2>/dev/null || true)"
        if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
            log "stopping running local broker $label (pid $pid)"
            kill "$pid" 2>/dev/null || true
        fi
    done
    sleep 0.2
}

install_local_git_hooks() {
    local repo="$SCRIPT_DIR"
    [ -d "$repo/.git" ] || return 0
    local hooks_dir="$repo/.git/hooks"
    if ! mkdir -p "$hooks_dir" 2>/dev/null; then
        warn "cannot create $hooks_dir; automatic post-pull config sync hook not installed"
        return 0
    fi
    local hook path
    for hook in post-merge post-rewrite; do
        path="$hooks_dir/$hook"
        if [ -e "$path" ] && ! grep -q 'opencode-config auto-sync hook' "$path" 2>/dev/null; then
            warn "keeping existing git hook $path (not replacing it with the config auto-sync hook)"
            continue
        fi
        cat >"$path" <<'EOF'
#!/bin/sh
# opencode-config auto-sync hook
repo=$(git rev-parse --show-toplevel 2>/dev/null) || exit 0
[ -x "$repo/server/sync-local-config.sh" ] || exit 0
exec "$repo/server/sync-local-config.sh"
EOF
        chmod 755 "$path"
    done
    log "installed git hook(s) post-merge/post-rewrite for automatic config sync after pull"
}

# --- 1. local OpenCode config -------------------------------------------
log "installing OpenCode config into $DEST (backup: $BACKUP)"
if [ -d "$DEST" ] && [ -n "$(ls -A "$DEST" 2>/dev/null)" ]; then
    mkdir -p "$BACKUP"
    cp -a "$DEST/." "$BACKUP/"
    log "backed up existing config -> $BACKUP"
fi
mkdir -p "$DEST/agents" "$DEST/plugins"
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
    if id -nG | tr ' ' '\n' | grep -qx llm; then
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
        warn "An admin must run: sudo ./server/install-server.sh   (see server/README.md)"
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
                server/install-llm-config.sh \
                server/files/usr/local/lib/opencode/launcher.md |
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
setup_local_llm() {
    log "local-llm: preparing a local llm service account on this machine"
    warn "this creates or changes the local 'llm' user and its OpenCode config."
    warn "cleanup: sudo userdel -r llm   (and remove its key from $SERVER if you added it)"
    warn "cleanup group membership: sudo gpasswd -d $ME llm"

    if [ "$DRY_RUN" -eq 1 ]; then
        log "dry-run: would create/configure the local llm account"
        return 0
    fi

    if ! getent passwd llm >/dev/null; then
        local shell
        shell="$(command -v zsh || command -v bash)"
        if getent group llm >/dev/null; then
            run_root "create the local llm service account (existing llm group)" \
                useradd -m -g llm -s "$shell" -c 'LLM service account' llm
        else
            run_root "create the local llm service account and group" \
                useradd -m -U -s "$shell" -c 'LLM service account' llm
        fi
    else
        log "local llm user already exists"
    fi

    # The wrapper only accepts launchers in group llm.
    if [ "$(id -nG "$ME" | tr ' ' '\n' | grep -cx llm)" -eq 0 ]; then
        run_root "allow $ME to launch the local llm account" usermod -aG llm "$ME"
        warn "log out and back in for the new llm group membership to take effect"
    fi

    local lhome lcfg
    lhome="$(getent passwd llm | cut -d: -f6)"
    if [ -z "$lhome" ]; then
        warn "llm user not found after creation; stopping local llm setup"
        return 0
    fi
    lcfg="$lhome/.config/opencode"
    LLM_TMPDIR="$(mktemp -d "${TMPDIR:-/tmp}/opencode-llm.XXXXXX")"

    run_root "fix llm home directory ownership" chown llm:llm "$lhome"
    run_root "fix existing llm config/ssh/local/opencode ownership" sh -c \
        'for d in "$@"; do if [ -e "$d" ]; then chown -R llm:llm "$d"; fi; done' _ \
        "$lhome/.config" "$lhome/.ssh" "$lhome/.local" "$lhome/.opencode"

    if [ -d "$lcfg" ] && [ -n "$(ls -A "$lcfg" 2>/dev/null)" ]; then
        local llm_backup="/tmp/opencode/backup-llm-$STAMP"
        run_root "back up the local llm OpenCode config" mkdir -p "$llm_backup"
        run_root "copy the local llm OpenCode config backup" cp -a "$lcfg/." "$llm_backup/"
        log "backed up existing local llm config -> $llm_backup"
    fi
    run_as_llm "create llm OpenCode config directories as llm" install -d -m 0755 "$lcfg" "$lcfg/agents" "$lcfg/plugins"
    run_root "fix llm config ownership" chown -R llm:llm "$lcfg"
    run_root "copy the OpenCode config for llm" cp -a "$SRC/." "$lcfg/"
    for f in "$lcfg"/agents/*.md; do
        [ -e "$f" ] || continue
        base="$(basename "$f")"
        if [ ! -e "$SRC/agents/$base" ]; then
            run_root "remove stale llm agent file: agents/$base" rm -f "$f"
        fi
    done
    run_root "fix llm config ownership" chown -R llm:llm "$lcfg"
    log "installed OpenCode config into $lcfg"

    # key for the llm user (MLDSA when the client supports it, else ed25519)
    local keytype="ed25519" keyfile="$lhome/.ssh/id_ed25519"
    if [ "$(ssh -Q key 2>/dev/null | grep -cx ssh-mldsa44-ed25519)" -gt 0 ]; then
        keytype="mldsa44-ed25519"
        keyfile="$lhome/.ssh/id_mldsa44_ed25519"
    fi
    run_as_llm "prepare llm SSH directory as llm" install -d -m 0700 "$lhome/.ssh"
    run_root "fix llm SSH directory ownership" chown llm:llm "$lhome/.ssh"
    # The llm home is not readable by the caller, so check as root.
    if ! run_root "check whether $keyfile exists for llm" test -f "$keyfile"; then
        run_as_llm "generate an SSH key for llm" \
            env HOME="$lhome" ssh-keygen -t "$keytype" -N '' -C "llm@$(hostname -s)" -f "$keyfile"
    fi
    run_root "fix llm SSH key permissions" chmod 600 "$keyfile"
    run_root "fix llm SSH public key permissions" chmod 644 "$keyfile.pub"

    if [ -n "${SERVER:-}" ] && [ "$SERVER_OK" -eq 1 ]; then
        local pub
        log "root command: cat $keyfile.pub"
        log "  why: read the llm public key so it can be authorized on $SERVER"
        pub="$(sudo cat "$keyfile.pub")"
        if ! ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new "$SERVER" "sudo -u llm grep -qF '$pub' /home/llm/.ssh/authorized_keys" 2>/dev/null; then
            printf '%s\n' "$pub" | ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new "$SERVER" \
                'sudo -u llm tee -a /home/llm/.ssh/authorized_keys >/dev/null'
            log "authorized llm@$(hostname -s) on $SERVER"
        fi
    fi

    cat >"$LLM_TMPDIR/ssh_config" <<EOF
Host $SERVER
    HostName $SERVER
    User llm
    IdentityFile $keyfile
    IdentitiesOnly yes
    ServerAliveInterval 30
    ServerAliveCountMax 3
EOF
    run_root "install llm SSH config" install -m 0600 -o llm -g llm "$LLM_TMPDIR/ssh_config" "$lhome/.ssh/config"

    cat >"$LLM_TMPDIR/llm-tunnel.json" <<EOF
{
  "enabled": true,
  "host": "$SERVER",
  "requiredAgentKeyFingerprint": null
}
EOF
    run_root "install llm tunnel config" install -m 0644 -o llm -g llm "$LLM_TMPDIR/llm-tunnel.json" "$lcfg/llm-tunnel.json"

    # Fetch the key as llm on the server; fall back to the caller's key.
    if ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new "$SERVER" 'sudo -u llm cat /home/llm/.config/opencode/local.key' >"$LLM_TMPDIR/local.key" 2>/dev/null \
        && [ -s "$LLM_TMPDIR/local.key" ]; then
        run_root "install the bearer key for llm" install -m 0600 -o llm -g llm "$LLM_TMPDIR/local.key" "$lcfg/local.key"
    else
        warn "could not fetch the bearer key for the local llm user"
        if [ -f "$DEST/local.key" ]; then
            run_root "copy the local bearer key for llm" install -m 0600 -o llm -g llm "$DEST/local.key" "$lcfg/local.key"
        fi
    fi

    # Minimal shell path for the llm user; the run helper also prepends it.
    local llm_shell rcfile
    llm_shell="$(getent passwd llm | cut -d: -f7)"
    case "$llm_shell" in
        */zsh) rcfile="$lhome/.zshrc" ;;
        */bash) rcfile="$lhome/.bashrc" ;;
        *) rcfile="$lhome/.profile" ;;
    esac
    run_root "ensure llm shell rc exists" touch "$rcfile"
    run_root "fix llm shell rc ownership" chown llm:llm "$rcfile"
    if ! grep -q '/usr/local/lib/opencode/bin' "$rcfile" 2>/dev/null; then
        printf '\n# OpenCode llm shim\nexport PATH="/usr/local/lib/opencode/bin:$HOME/.local/bin:$PATH"\n' >"$LLM_TMPDIR/shim-path"
        run_root "add the OpenCode shim to llm's shell" sh -c 'cat "$1" >> "$2"' _ "$LLM_TMPDIR/shim-path" "$rcfile"
    fi

    # Give the local llm account a real OpenCode binary even when OpenCode was
    # installed only in the human's home. If the launcher is already installed,
    # its real binary is handled by server/install-server.sh.
    local human_bin=""
    for candidate in "$HOME/.opencode/bin/opencode" "$HOME/.local/bin/opencode" /usr/bin/opencode; do
        if [ -x "$candidate" ] && [ "$(readlink -f "$candidate" 2>/dev/null || true)" != "/usr/local/bin/opencode" ]; then
            human_bin="$candidate"
            break
        fi
    done
    if [ -z "$human_bin" ]; then
        candidate="$(command -v opencode 2>/dev/null || true)"
        if [ -n "$candidate" ] && [ "$(readlink -f "$candidate" 2>/dev/null || true)" != "/usr/local/bin/opencode" ]; then
            human_bin="$candidate"
        fi
    fi
    if [ -n "$human_bin" ]; then
        run_as_llm "create the llm OpenCode binary directory as llm" install -d -m 0755 "$lhome/.opencode/bin"
        run_root "fix llm .opencode ownership" chown -R llm:llm "$lhome/.opencode"
        run_root "copy the OpenCode binary for the llm account" install -m 0755 -o llm -g llm "$human_bin" "$lhome/.opencode/bin/opencode"
    elif [ ! -x "$lhome/.opencode/bin/opencode" ] && [ ! -x /usr/bin/opencode ]; then
        warn "no OpenCode binary found for llm; install OpenCode or set OPENCODE_REAL_BIN"
    fi

    rm -rf "$LLM_TMPDIR"
    LLM_TMPDIR=""

    log "mirroring on-server setup: installing the local launcher/broker and graphical prompt tool"
    if bash "$SCRIPT_DIR/server/install-server.sh"; then
        log "local launcher/broker and graphical approval prompt installed"
    else
        warn "local launcher/broker setup failed; run: $SCRIPT_DIR/server/install-server.sh"
    fi
    run_root "fix llm home ownership after setup" sh -c \
        'for d in "$@"; do if [ -e "$d" ]; then chown -R llm:llm "$d"; fi; done' _ \
        "$lhome/.config" "$lhome/.ssh" "$lhome/.local" "$lhome/.opencode"
    log "local llm setup complete (run 'opencode' from a graphical session to use the local graphical broker)"
}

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
has_any_swap() {
    [ -n "$(swapon --show --noheadings 2>/dev/null)" ]
}

has_zram_active() {
    swapon --show=NAME --noheadings 2>/dev/null | grep -qE '^/dev/zram[0-9]+'
}

has_swapfile_active() {
    swapon --show=NAME --noheadings 2>/dev/null | grep -qx '/swapfile'
}

valid_swap_size() {
    [[ "${1:-}" =~ ^[1-9][0-9]*[MG]$ ]]
}

create_zram() {
    local size="$1"
    if ! valid_swap_size "$size"; then
        warn "invalid zram size '$size' (use e.g. 4G or 2048M)"
        return 1
    fi
    local init_repo="$SCRIPT_DIR/server/files"
    local conf_tmp
    conf_tmp="$(mktemp)"
    cat >"$conf_tmp" <<EOF
# zram compressed swap (managed by opencode-config)
ZRAM_SIZE="$size"
ZRAM_ALGORITHM="zstd"
ZRAM_PRIORITY="100"
ZRAM_DEVICE="/dev/zram0"
EOF
    run_root "create /etc/conf.d directory" install -d -m 0755 /etc/conf.d
    run_root "install zram config" install -m 0644 -o root -g root "$conf_tmp" /etc/conf.d/zram
    rm -f "$conf_tmp"

    if [ -d /run/systemd/system ]; then
        run_root "install zram helper scripts" install -d -m 0755 /usr/local/lib/opencode
        run_root "install zram start script" install -m 0755 "$init_repo/usr/local/lib/opencode/zram-start.sh" /usr/local/lib/opencode/zram-start.sh
        run_root "install zram stop script" install -m 0755 "$init_repo/usr/local/lib/opencode/zram-stop.sh" /usr/local/lib/opencode/zram-stop.sh
        run_root "install zram systemd unit" install -m 0644 "$init_repo/etc/systemd/system/zram-swap.service" /etc/systemd/system/zram-swap.service
        run_root "reload systemd" systemctl daemon-reload
        if ! run_root "enable zram-swap at boot" systemctl enable zram-swap.service; then
            warn "could not enable zram-swap.service"
        fi
        if run_root "start zram-swap now" systemctl start zram-swap.service; then
            log "zram swap configured (${size}, zstd) and started via zram-swap.service"
        else
            warn "could not start zram-swap.service now; it is configured for next boot"
        fi
    elif have rc-service; then
        run_root "install zram OpenRC service" install -m 0755 "$init_repo/etc/init.d/zram" /etc/init.d/zram
        if ! run_root "enable zram at boot" rc-update add zram boot; then
            warn "could not add zram to the boot runlevel"
        fi
        if run_root "start zram now" rc-service zram start; then
            log "zram swap configured (${size}, zstd) and started via rc-service zram"
        else
            warn "could not start zram now; it is configured for next boot"
        fi
    else
        warn "unknown init system; zram was not configured"
        return 1
    fi
    has_zram_active
}

create_swapfile() {
    local size="${1:-${OPENCODE_SWAPFILE_SIZE:-4G}}"
    if ! valid_swap_size "$size"; then
        warn "invalid swapfile size '$size' (use e.g. 4G or 2048M)"
        return 1
    fi
    local mb
    if [[ "$size" =~ ^([0-9]+)G$ ]]; then
        mb=$((BASH_REMATCH[1] * 1024))
    else
        mb=${size%M}
    fi
    if [ -e /swapfile ]; then
        if [ ! -f /swapfile ] || [ -L /swapfile ]; then
            warn "/swapfile exists but is not a regular file; refusing to touch it"
            return 1
        fi
        if has_swapfile_active; then
            log "/swapfile is already active swap"
            return 0
        fi
        if [ -t 0 ] && ask_yes_default "Existing inactive /swapfile found. Remove and recreate it?"; then
            run_root "remove inactive old /swapfile" rm -f /swapfile
        else
            warn "/swapfile already exists but is not active; refusing to overwrite it"
            return 1
        fi
    fi
    local avail_kb needed_kb
    avail_kb="$(df -Pk / 2>/dev/null | awk 'NR==2 {print $4}')"
    needed_kb=$((mb * 1024))
    if [ -n "${avail_kb:-}" ] && [ "$avail_kb" -lt $((needed_kb + 524288)) ]; then
        warn "not enough free space on / for a ${size} swapfile (keep at least 512 MiB headroom)"
        return 1
    fi
    local fstype
    fstype="$(findmnt -n -o FSTYPE -T / 2>/dev/null || true)"
    if [ "$fstype" = "btrfs" ]; then
        log "btrfs detected: clearing compression and setting NOCOW (chattr +C) before allocating"
        if ! run_root "create empty swapfile" touch /swapfile; then
            warn "could not create /swapfile"
            return 1
        fi
        if have btrfs; then
            # A compression property (explicit or inherited) makes chattr +C
            # fail with EOPNOTSUPP; clear it on the empty file first.
            if ! run_root "clear compression property on /swapfile" \
                btrfs property set /swapfile compression "" 2>/dev/null; then
                if ! run_root "disable compression on /swapfile" \
                    btrfs property set /swapfile compression none 2>/dev/null; then
                    run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
                    warn "could not clear btrfs compression property on /swapfile (install btrfs-progs)"
                    return 1
                fi
            fi
        else
            warn "btrfs command not found; cannot clear compression property before chattr +C"
        fi
        run_root "clear compression flag on /swapfile" chattr -c /swapfile 2>/dev/null || true
        if ! run_root "disable COW on /swapfile (required for btrfs swapfiles)" chattr +C /swapfile; then
            run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
            warn "chattr +C failed on /swapfile; btrfs swapfiles require no compression + NOCOW (install e2fsprogs/chattr and btrfs-progs)"
            return 1
        fi
    fi
    log "creating a ${size} swapfile at /swapfile for tmpfs spill"
    if ! run_root "allocate ${size} swapfile" fallocate -l "$size" /swapfile 2>/dev/null; then
        if ! run_root "allocate ${size} swapfile with dd" dd if=/dev/zero of=/swapfile bs=1M count="$mb" status=none; then
            run_root "remove incomplete /swapfile" rm -f /swapfile 2>/dev/null || true
            warn "could not allocate /swapfile"
            return 1
        fi
    fi
    if ! run_root "set swapfile permissions" chmod 600 /swapfile ||
        ! run_root "format swapfile" mkswap /swapfile; then
        run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
        warn "could not format /swapfile"
        return 1
    fi
    if ! run_root "enable swapfile" swapon --priority 10 /swapfile; then
        run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
        if [ "$fstype" = "btrfs" ]; then
            warn "swapon failed on btrfs /swapfile (requires NOCOW, no compression, and a single-device btrfs profile for the swapfile)"
        else
            warn "could not enable /swapfile"
        fi
        return 1
    fi
    run_root "persist /swapfile in /etc/fstab" sh -c \
        'grep -qE "^/swapfile[[:space:]]" /etc/fstab || printf "/swapfile none swap defaults,pri=10 0 0\n" >> /etc/fstab'
    log "created and enabled /swapfile (${size}, priority 10); it is also listed in /etc/fstab"
    return 0
}

prompt_swapfile_size() {
    local default="${OPENCODE_SWAPFILE_SIZE:-4G}"
    if ! valid_swap_size "$default"; then
        default="4G"
    fi
    if [ ! -t 0 ]; then
        printf '%s\n' "$default"
        return 0
    fi
    local reply
    while :; do
        if ! read -r -p "Swapfile size (e.g. 4G or 2048M) [$default]: " reply; then
            printf '%s\n' "$default"
            return 0
        fi
        [ -n "$reply" ] || reply="$default"
        if valid_swap_size "$reply"; then
            printf '%s\n' "$reply"
            return 0
        fi
        warn "invalid swapfile size '$reply' (use a number followed by G or M)"
    done
}

setup_swap_devices() {
    local zram_size="${OPENCODE_ZRAM_SIZE:-4G}"
    if has_zram_active; then
        log "zram swap is already active"
    elif [ -t 0 ]; then
        if ask_yes_default "Create compressed zram swap (${zram_size}, zstd, priority 100)?"; then
            create_zram "$zram_size" || warn "zram setup failed"
        fi
    else
        warn "no zram swap active; skipping zram prompt (non-interactive)"
    fi

    if has_swapfile_active; then
        log "/swapfile is already active swap"
    elif [ -t 0 ]; then
        if ask_yes_default "Create and enable a disk swapfile at /swapfile (fallback after zram)?"; then
            local swap_size
            swap_size="$(prompt_swapfile_size)"
            create_swapfile "$swap_size" || warn "swapfile setup failed"
        fi
    else
        warn "no /swapfile swap active; skipping swapfile prompt (non-interactive)"
    fi

    has_any_swap
}

configure_tmp_ram() {
    local fstype init_repo
    fstype="$(findmnt -n -o FSTYPE /tmp 2>/dev/null || true)"
    if [ "$fstype" = "tmpfs" ]; then
        log "/tmp is already RAM-backed (tmpfs)"
        if ! setup_swap_devices; then
            warn "no zram/swap is configured; tmpfs /tmp cannot spill under pressure"
        fi
        return 0
    fi
    if ! setup_swap_devices; then
        warn "refusing to make /tmp tmpfs without a spill target (zram/swap)"
        return 0
    fi
    init_repo="$SCRIPT_DIR/server/files"
    if [ -d /run/systemd/system ]; then
        run_root "install tmp-ram helper scripts" install -d -m 0755 /usr/local/lib/opencode
        run_root "install tmp-ram start script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-start.sh" /usr/local/lib/opencode/tmp-ram-start.sh
        run_root "install tmp-ram stop script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-stop.sh" /usr/local/lib/opencode/tmp-ram-stop.sh
        run_root "install tmp-ram systemd unit" install -m 0644 "$init_repo/etc/systemd/system/tmp-ram.service" /etc/systemd/system/tmp-ram.service
        run_root "reload systemd" systemctl daemon-reload
        run_root "enable tmp-ram at boot" systemctl enable tmp-ram.service
        log "configured tmp-ram.service (next boot; shadow at /var/tmp/tmp-shadow)"
    elif have rc-service; then
        run_root "install tmp-ram helper scripts" install -d -m 0755 /usr/local/lib/opencode
        run_root "install tmp-ram start script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-start.sh" /usr/local/lib/opencode/tmp-ram-start.sh
        run_root "install tmp-ram stop script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-stop.sh" /usr/local/lib/opencode/tmp-ram-stop.sh
        run_root "install tmp-ram OpenRC service" install -m 0755 "$init_repo/etc/init.d/tmp-ram" /etc/init.d/tmp-ram
        run_root "enable tmp-ram at boot" rc-update add tmp-ram boot
        log "configured OpenRC tmp-ram (next boot; shadow at /var/tmp/tmp-shadow)"
    else
        warn "unknown init system; not configuring /tmp"
    fi
}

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
    log "next: have an admin run server/install-server.sh on $SERVER (once)"
fi
