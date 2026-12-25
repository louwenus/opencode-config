#!/usr/bin/env bash
# One-time OpenCode/llm server setup.
#
# Run this as your normal user (NOT root) from the repo. It builds the Rust
# programs as you, in a user-owned cargo target directory, then uses sudo only
# for the root-owned install steps (binaries, sudo policy, /run/opencode,
# boot files, llm config).
#
# Usage:
#   ./server/install-server.sh
#   ./server/install-server.sh --configure-tmp
#   ./server/install-server.sh --force-tmp   # configure tmp-ram even without swap
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
FILES="$HERE/files"
RUST="$HERE/rust"
STAMP="$(date +%Y%m%d-%H%M%S)"
BACKUP="/var/backups/opencode/server-$STAMP"
CONFIGURE_TMP=0
FORCE_TMP=0
TARGET_DIR="${OPENCODE_LLM_TARGET_DIR:-$HOME/.cache/opencode-llm/target}"
BIN_DIR=""
USER_NAME="$(id -un)"
USER_TOOLCHAIN=""

for arg in "$@"; do
    case "$arg" in
        --configure-tmp) CONFIGURE_TMP=1 ;;
        --force-tmp) CONFIGURE_TMP=1; FORCE_TMP=1 ;;
        -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
        *) echo "unknown argument: $arg" >&2; exit 2 ;;
    esac
done

if [ "$(id -u)" -eq 0 ]; then
    echo "run this as your normal user, not root; it calls sudo only for root steps" >&2
    exit 1
fi
if ! getent passwd llm >/dev/null || ! getent group llm >/dev/null; then
    echo "the llm user and group must exist before running this script" >&2
    exit 1
fi
LLM_HOME="$(getent passwd llm | cut -d: -f6)"

log() { printf '[server-setup] %s\n' "$*"; }
run_root() {
    local why="$1"; shift
    log "sudo command: $*"
    log "  why: $why"
    sudo "$@"
}
run_as_llm() {
    local why="$1"; shift
    local llm_uid llm_gid
    llm_uid="$(getent passwd llm 2>/dev/null | cut -d: -f3 || true)"
    llm_gid="$(getent passwd llm 2>/dev/null | cut -d: -f4 || true)"
    if have setpriv && [ -n "$llm_uid" ] && [ -n "$llm_gid" ]; then
        run_root "$why" setpriv --reuid "$llm_uid" --regid "$llm_gid" --init-groups -- "$@"
    elif have runuser; then
        run_root "$why" runuser -u llm -- "$@"
    else
        log "WARNING: neither setpriv nor runuser is available; cannot run as llm: $*"
        return 1
    fi
}
have() { command -v "$1" >/dev/null 2>&1; }

backup_if_exists() {
    local dst="$1"
    if run_root "check whether $dst exists" test -e "$dst"; then
        run_root "create the backup directory" mkdir -p "$BACKUP"
        run_root "back up $dst" cp -a "$dst" "$BACKUP/$(basename "$dst")"
        log "backed up $dst -> $BACKUP/$(basename "$dst")"
    fi
}

install_file() {
    local src="$1" dst="$2" mode="$3" owner="${4:-root}" group="${5:-root}" backup="${6:-yes}"
    if [ "$backup" = yes ]; then
        backup_if_exists "$dst"
    else
        log "skipping backup of $dst (rebuild from repo history instead)"
    fi
    run_root "remove any old $dst" rm -f "$dst"
    run_root "install $dst" install -D -m "$mode" -o "$owner" -g "$group" "$src" "$dst"
    log "installed $dst"
}

remove_stale() {
    local path="$1"
    if run_root "check whether stale $path exists" test -e "$path"; then
        run_root "create the backup directory" mkdir -p "$BACKUP"
        run_root "back up stale $path" cp -a "$path" "$BACKUP/$(basename "$path")" 2>/dev/null || true
        run_root "remove stale $path" rm -f "$path"
        log "removed stale $path (backup in $BACKUP)"
    fi
}

rust_works() {
    have cargo && have rustc && cargo --version >/dev/null 2>&1 && rustc --version >/dev/null 2>&1
}

ensure_rust() {
    if rust_works; then
        log "cargo found: $(command -v cargo) ($(cargo --version 2>/dev/null))"
        if have rustup; then
            USER_TOOLCHAIN="$(rustup default 2>/dev/null | awk '{print $1}')"
            if [ -n "$USER_TOOLCHAIN" ]; then
                log "your rustup default: $USER_TOOLCHAIN"
            else
                log "your rustup has no default; installing nightly and setting it as default"
                rustup toolchain install nightly
                rustup default nightly
                USER_TOOLCHAIN="nightly"
            fi
        else
            log "cargo is not managed by rustup; no rustup default to copy"
        fi
        return 0
    fi
    log "cargo/rustc is not usable; installing or repairing Rust for $USER_NAME (no root)"
    if ! have rustup; then
        if declare -F base_try_repo_package >/dev/null 2>&1 && base_try_repo_package rustup; then
            log "installed rustup from the configured repository"
            export PATH="/usr/local/bin:/usr/bin:$PATH"
        fi
    fi
    if have rustup; then
        USER_TOOLCHAIN="$(rustup default 2>/dev/null | awk '{print $1}')"
        if [ -z "$USER_TOOLCHAIN" ]; then
            log "no rustup default toolchain; installing nightly"
            rustup toolchain install nightly
            rustup default nightly
            USER_TOOLCHAIN="nightly"
        else
            log "rustup default is $USER_TOOLCHAIN; installing/repairing it"
            if ! rustup toolchain install "$USER_TOOLCHAIN"; then
                log "could not install $USER_TOOLCHAIN; falling back to nightly"
                rustup toolchain install nightly
                rustup default nightly
                USER_TOOLCHAIN="nightly"
            else
                rustup default "$USER_TOOLCHAIN"
            fi
        fi
        export PATH="$HOME/.cargo/bin:$PATH"
    else
        log "installing rustup with nightly as the default (user-level)"
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
            | sh -s -- -y --profile minimal --default-toolchain nightly
        export PATH="$HOME/.cargo/bin:$PATH"
        USER_TOOLCHAIN="nightly"
    fi
    if ! rust_works; then
        log "ERROR: cargo/rustc is still not usable after installation"
        exit 1
    fi
}

build_rust() {
    ensure_rust
    mkdir -p "$TARGET_DIR"
    BIN_DIR="$TARGET_DIR/release"
    log "building Rust binaries as $USER_NAME with CARGO_TARGET_DIR=$TARGET_DIR"
    if [ -f "$RUST/Cargo.lock" ]; then
        CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --locked --manifest-path "$RUST/Cargo.toml"
    else
        CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --manifest-path "$RUST/Cargo.toml"
    fi
    for binary in opencode-launcher opencode-broker opencode-local-broker opencode-gui opencode-askpass-client opencode-run opencode-session-run opencode-sudo opencode-tunnel-daemon; do
        if [ ! -x "$BIN_DIR/$binary" ]; then
            log "ERROR: build did not produce $binary"
            exit 1
        fi
    done
}

configure_llm_rustup() {
    local want="${USER_TOOLCHAIN:-nightly}"
    local lhome lrustup
    lhome="$(getent passwd llm | cut -d: -f6)"
    lrustup=""
    for candidate in /usr/bin/rustup /usr/local/bin/rustup; do
        if [ -x "$candidate" ]; then
            lrustup="$candidate"
            break
        fi
    done
    if [ -z "$lrustup" ]; then
        for candidate in "$lhome/.cargo/bin/rustup" "$lhome/.local/bin/rustup"; do
            if run_root "check whether $candidate exists for llm" test -x "$candidate"; then
                lrustup="$candidate"
                break
            fi
        done
    fi
    if [ -z "$lrustup" ]; then
        log "llm has no rustup; no default toolchain to copy"
        return 0
    fi
    log "copying your rustup default '$want' to the llm account"
    if ! run_as_llm "install $want for llm's rustup" \
        env HOME="$lhome" "$lrustup" toolchain install "$want"; then
        log "WARNING: could not install $want for llm; continuing"
        return 0
    fi
    if ! run_as_llm "set llm's rustup default to $want" \
        env HOME="$lhome" "$lrustup" default "$want"; then
        log "WARNING: could not set llm's default to $want; continuing"
    fi
}

log "OpenCode llm server setup"
log "repo: $HERE"
log "running as: $USER_NAME"
log "backup directory: $BACKUP"
log "root steps will use sudo"

# --- base packages -------------------------------------------------------
# shellcheck source=install-lib/base-packages.sh
. "$HERE/install-lib/base-packages.sh"
ensure_base_packages

# --- real OpenCode binary -------------------------------------------------
REAL=""
for candidate in /usr/bin/opencode "$LLM_HOME/.opencode/bin/opencode"; do
    if [ -x "$candidate" ]; then
        REAL="$candidate"
        break
    fi
done
if [ -z "$REAL" ] && have opencode; then
    REAL="$(readlink -f "$(command -v opencode)")"
fi
if [ -z "$REAL" ]; then
    log "WARNING: no real opencode binary found; the wrapper will auto-detect at runtime"
else
    log "real opencode binary: $REAL"
    if [ "$(readlink -f "$REAL" 2>/dev/null || true)" = "/usr/local/bin/opencode" ]; then
        log "ERROR: refusing to replace the only opencode binary; move it aside first"
        exit 1
    fi
fi

# --- build as the invoking user, install with sudo -----------------------
log "why: the launcher, distant broker, local broker, native GUI dialog, tunnel daemon, askpass client, run helper, session helper and sudo shim are Rust programs"
build_rust

install_file "$BIN_DIR/opencode-launcher" /usr/local/bin/opencode 0755 root root
install_file "$BIN_DIR/opencode-broker" /usr/local/lib/opencode/broker 0755 root root
install_file "$BIN_DIR/opencode-local-broker" /usr/local/lib/opencode/local-broker 0755 root root
install_file "$BIN_DIR/opencode-gui" /usr/local/lib/opencode/opencode-gui 0755 root root
install_file "$BIN_DIR/opencode-tunnel-daemon" /usr/local/lib/opencode/tunnel-daemon 0755 root root
install_file "$BIN_DIR/opencode-askpass-client" /usr/local/lib/opencode/askpass-client 0755 root root
install_file "$BIN_DIR/opencode-run" /usr/local/lib/opencode/run-opencode 0755 root root
# Setuid root: validates the launching user/cwd, creates a private mount
# namespace with an ID-mapped view of a directory under the launcher's home,
# then drops to llm before execing run-opencode. Never keep backups of this
# setuid binary; rebuild from repo history if an older version is needed.
if run_root "check for old session-run backups" sh -c '[ -d /var/backups/opencode ] && find /var/backups/opencode -type f -name session-run -print -quit | grep -q .'; then
    run_root "remove old setuid session-run backups" sh -c 'find /var/backups/opencode -type f -name session-run -delete'
fi
install_file "$BIN_DIR/opencode-session-run" /usr/local/lib/opencode/session-run 4755 root root no
run_root "ensure setuid bit on session-run" chmod 4755 /usr/local/lib/opencode/session-run
if ! run_root "verify session-run root:root 4755" sh -c 'set -- $(stat -c "%U:%G %a" /usr/local/lib/opencode/session-run); [ "$1" = "root:root" ] && [ "$2" = "4755" ]'; then
    log "error: session-run is not root:root 4755; setuid helper installation failed"
    exit 1
fi
if findmnt -no OPTIONS -T /usr/local/lib/opencode 2>/dev/null | tr ',' '\n' | grep -qx nosuid; then
    log "WARNING: /usr/local/lib/opencode is mounted nosuid; setuid session-run will not work"
fi
install_file "$BIN_DIR/opencode-sudo" /usr/local/lib/opencode/bin/sudo 0755 root root
remove_stale /usr/local/lib/opencode/broker.py
remove_stale /usr/local/lib/opencode/run-opencode.py
remove_stale /usr/local/lib/opencode/launcher.md

install_file "$FILES/usr/local/lib/opencode/askpass.sh" /usr/local/lib/opencode/askpass.sh 0755 root root
install_file "$FILES/usr/local/lib/opencode/tmp-ram-start.sh" /usr/local/lib/opencode/tmp-ram-start.sh 0755 root root
install_file "$FILES/usr/local/lib/opencode/tmp-ram-stop.sh" /usr/local/lib/opencode/tmp-ram-stop.sh 0755 root root
run_root "create /usr/local/lib/opencode/bin" install -d -m 0755 -o root -g root /usr/local/lib/opencode/bin

# --- /run/opencode -------------------------------------------------------
log "why: per-session broker sockets need a shared, auto-created runtime directory"
if [ -d /run/systemd/system ]; then
    install_file "$FILES/etc/tmpfiles.d/opencode.conf" /etc/tmpfiles.d/opencode.conf 0644 root root
    run_root "create the /run/opencode tmpfiles entry" systemd-tmpfiles --create /etc/tmpfiles.d/opencode.conf
    run_root "create /run/opencode" mkdir -p /run/opencode /run/opencode/workspaces
    run_root "set /run/opencode group" chown root:llm /run/opencode /run/opencode/workspaces
    run_root "set /run/opencode mode" chmod 3770 /run/opencode
    run_root "set /run/opencode/workspaces mode" chmod 3770 /run/opencode/workspaces
    log "systemd tmpfiles handles /run/opencode at boot"
elif have rc-service && [ -d /etc/init.d ]; then
    install_file "$FILES/etc/init.d/opencode-runtime" /etc/init.d/opencode-runtime 0755 root root
    run_root "enable /run/opencode at boot" rc-update add opencode-runtime default
    run_root "start the /run/opencode service" rc-service opencode-runtime restart
    log "OpenRC opencode-runtime handles /run/opencode at boot"
else
    run_root "create /run/opencode" mkdir -p /run/opencode /run/opencode/workspaces
    run_root "set /run/opencode group" chown root:llm /run/opencode /run/opencode/workspaces
    run_root "set /run/opencode mode" chmod 3770 /run/opencode
    run_root "set /run/opencode/workspaces mode" chmod 3770 /run/opencode/workspaces
    log "WARNING: unknown init system; created /run/opencode now (recreate it at boot)"
fi

log "why: persistent OpenCode workspace state and shared credentials need a private llm-owned directory"
run_root "create /home/llm/sessions" install -d -m 0700 -o llm -g llm "$LLM_HOME/sessions"

# --- sudo policy ---------------------------------------------------------
log "why: members of group llm must be able to run OpenCode as llm without a password"
TMP_SUDO="$(mktemp)"
printf '%%llm ALL=(llm) NOPASSWD: ALL\n' >"$TMP_SUDO"
if ! visudo -cf "$TMP_SUDO" >/dev/null; then
    rm -f "$TMP_SUDO"
    log "ERROR: generated sudoers fragment is invalid"
    exit 1
fi
install_file "$TMP_SUDO" /etc/sudoers.d/50-llm 0440 root root
rm -f "$TMP_SUDO"
log "installed /etc/sudoers.d/50-llm: %llm may run as llm without a password"
log "members of group llm: $(getent group llm | cut -d: -f4)"
if ! run_root "validate the full sudoers configuration" sh -c 'visudo -c >/dev/null'; then
    log "ERROR: the system sudoers configuration is invalid"
    exit 1
fi

# --- llm OpenCode instructions ------------------------------------------
log "why: install the on-demand agent docs and point instructions at their index"
LLM_CFG="$LLM_HOME/.config/opencode"
BUNDLE_DOCS="$HERE/../client/opencode/docs"
run_root "fix existing llm config/ownership" sh -c \
    'for d in "$@"; do if [ -e "$d" ]; then chown -R llm:llm "$d"; fi; done' _ "$LLM_CFG"
if run_root "check whether $LLM_CFG exists" test -d "$LLM_CFG"; then
    if [ -d "$BUNDLE_DOCS" ]; then
        run_root "create llm docs directory" install -d -m 0755 -o llm -g llm "$LLM_CFG/docs"
        for doc in "$BUNDLE_DOCS"/*; do
            [ -e "$doc" ] || continue
            mode=0644
            [ -x "$doc" ] && mode=0755
            install_file "$doc" "$LLM_CFG/docs/$(basename "$doc")" "$mode" llm llm
        done
        remove_stale "$LLM_CFG/launcher.md"
    else
        log "WARNING: $BUNDLE_DOCS not found; agent docs were not installed"
    fi
    if run_root "check whether $LLM_CFG/opencode.json exists" test -f "$LLM_CFG/opencode.json"; then
        backup_if_exists "$LLM_CFG/opencode.json"
        if have python3; then
            if ! run_root "add docs/AGENT_RULES.md to the llm OpenCode instructions" \
                python3 - "$LLM_CFG/opencode.json" "$LLM_CFG/docs/AGENT_RULES.md" <<'PY'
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
                log "added docs instructions to $LLM_CFG/opencode.json"
            else
                log "WARNING: could not patch the llm OpenCode instructions; continuing"
            fi
            run_root "fix llm OpenCode ownership" chown llm:llm "$LLM_CFG/opencode.json"
            run_root "fix llm OpenCode modes" chmod 0644 "$LLM_CFG/opencode.json"
        else
            log "WARNING: python3 not found; add $LLM_CFG/docs/AGENT_RULES.md to the instructions array manually"
        fi
    else
        log "WARNING: $LLM_CFG/opencode.json not found; agent docs installed only"
    fi
    run_root "fix existing llm .local ownership" sh -c \
        'for d in "$@"; do if [ -e "$d" ]; then chown -R llm:llm "$d"; fi; done' _ "$LLM_HOME/.local"
    run_as_llm "create llm .local/bin as llm" install -d -m 0755 "$LLM_HOME/.local/bin"
    run_root "fix llm .local ownership" chown -R llm:llm "$LLM_HOME/.local"
    run_root "link the sudo shim for llm" ln -sfn /usr/local/lib/opencode/bin/sudo "$LLM_HOME/.local/bin/sudo"
    run_root "fix the sudo shim link ownership" chown -h llm:llm "$LLM_HOME/.local/bin/sudo"
    log "linked $LLM_HOME/.local/bin/sudo -> /usr/local/lib/opencode/bin/sudo"
    LLM_SHELL="$(getent passwd llm | cut -d: -f7 || true)"
    case "$LLM_SHELL" in
        */zsh) LLM_RC="$LLM_HOME/.zshrc" ;;
        */bash) LLM_RC="$LLM_HOME/.bashrc" ;;
        *) LLM_RC="$LLM_HOME/.profile" ;;
    esac
    backup_if_exists "$LLM_RC"
    run_root "ensure llm shell rc exists" touch "$LLM_RC"
    run_root "fix llm shell rc ownership" chown llm:llm "$LLM_RC"
    if ! run_root "check llm's shell rc for the shim path" grep -q '/usr/local/lib/opencode/bin' "$LLM_RC"; then
        TMP_RC="$(mktemp)"
        printf '\n# OpenCode llm sudo shim\nexport PATH="/usr/local/lib/opencode/bin:$HOME/.local/bin:$PATH"\n' >"$TMP_RC"
        run_root "add the OpenCode shim to llm's shell" sh -c 'cat "$1" >> "$2"' _ "$TMP_RC" "$LLM_RC"
        rm -f "$TMP_RC"
        log "added the OpenCode shim to $LLM_RC"
    fi
else
    log "WARNING: $LLM_CFG does not exist; skipping llm OpenCode instructions"
fi

# --- copy your rustup default to llm -------------------------------------
configure_llm_rustup

# --- visual prompt dialogs ------------------------------------------------
log "why: approve sudo requests with the bundled native opencode-gui dialog"
if have zenity || have kdialog || have yad; then
    log "native opencode-gui dialog installed; fallback dialog tool also available"
else
    log "native opencode-gui dialog installed (no GTK/Qt or zenity fallback needed)"
fi

# --- optional RAM-backed /tmp -------------------------------------------
log "why: optional RAM-backed /tmp, requested with --configure-tmp"
if [ "$CONFIGURE_TMP" -eq 1 ]; then
    if [ "$(findmnt -n -o FSTYPE /tmp 2>/dev/null)" = "tmpfs" ]; then
        log "/tmp is already tmpfs; nothing to do"
    else
        SWAP_OK=0
        if [ -n "$(swapon --show --noheadings 2>/dev/null)" ]; then SWAP_OK=1; fi
        for z in /sys/block/zram*/disksize; do
            [ -e "$z" ] || continue
            [ "$(cat "$z" 2>/dev/null || echo 0)" -gt 0 ] && SWAP_OK=1
        done
        if [ "$SWAP_OK" -eq 0 ] && [ "$FORCE_TMP" -eq 0 ]; then
            log "WARNING: no zram/swap configured; tmpfs /tmp could not spill. Use --force-tmp to configure anyway."
        else
            if [ -d /run/systemd/system ]; then
                install_file "$FILES/etc/systemd/system/tmp-ram.service" /etc/systemd/system/tmp-ram.service 0644 root root
                run_root "reload systemd" systemctl daemon-reload
                run_root "enable tmp-ram at boot" systemctl enable tmp-ram.service
                log "configured systemd tmp-ram.service (takes effect next boot; not started now)"
            elif have rc-service && [ -d /etc/init.d ]; then
                install_file "$FILES/etc/init.d/tmp-ram" /etc/init.d/tmp-ram 0755 root root
                run_root "enable tmp-ram at boot" rc-update add tmp-ram boot
                log "configured OpenRC tmp-ram (takes effect next boot; not started now)"
            else
                log "WARNING: unknown init system; not configuring /tmp"
            fi
            log "shadow of the on-disk /tmp will be at /var/tmp/tmp-shadow"
        fi
    fi
fi

run_root "fix llm home managed directory ownership" sh -c \
    'for d in "$@"; do if [ -e "$d" ]; then chown -R llm:llm "$d"; fi; done' _ \
    "$LLM_HOME/.config" "$LLM_HOME/.ssh" "$LLM_HOME/.local" "$LLM_HOME/.opencode" "$LLM_HOME/sessions"
run_root "ensure /home/llm/sessions is private" chmod 0700 "$LLM_HOME/sessions"

echo
log "server setup complete (built as $USER_NAME, installed with sudo)"
log "logs: /run/opencode/workspaces/*/broker.log"
if [ -n "$REAL" ]; then
    log "launch test: opencode --version"
fi
