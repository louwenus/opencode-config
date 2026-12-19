# Local llm service account setup (sourced by install.sh).
# shellcheck shell=bash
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
        local llm_backup="${BACKUP_ROOT:-/tmp/opencode}/backup-llm-$STAMP"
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
    for f in "$lcfg"/docs/*; do
        [ -e "$f" ] || continue
        base="$(basename "$f")"
        if [ ! -e "$SRC/docs/$base" ]; then
            run_root "remove stale llm doc: docs/$base" rm -f "$f"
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
