# Local approval broker, SSH config and git hooks (sourced by install.sh).
# shellcheck shell=bash
setup_local_broker() {
    [ "$LOCAL_BROKER" = yes ] || { log "local approval broker left alone"; return 0; }
    log "setting up local approval broker (native local dialogs for remote approvals)"
    if [ "$DRY_RUN" -eq 1 ]; then
        log "dry-run: would build/install $LOCAL_BROKER_BIN and configure the reverse approval socket"
        return 0
    fi
    mkdir -p "$HOME/.local/bin" "$LOCAL_BROKER_STATE"
    chmod 700 "$LOCAL_BROKER_STATE"

    local built="" built_gui="" built_tunnel=""
    local target_dir="${OPENCODE_LLM_TARGET_DIR:-$HOME/.cache/opencode-llm/target}"
    if have cargo && [ -f "$SCRIPT_DIR/server/rust/Cargo.toml" ]; then
        log "building local broker, native dialog helper and tunnel daemon (opencode-local-broker, opencode-gui, opencode-tunnel-daemon)"
        if CARGO_TARGET_DIR="$target_dir" cargo build --release --quiet \
            --manifest-path "$SCRIPT_DIR/server/rust/Cargo.toml" \
            --bin opencode-local-broker --bin opencode-gui --bin opencode-tunnel-daemon; then
            built="$target_dir/release/opencode-local-broker"
            built_gui="$target_dir/release/opencode-gui"
            built_tunnel="$target_dir/release/opencode-tunnel-daemon"
        else
            warn "cargo build of the local broker/GUI/tunnel daemon failed"
        fi
    fi
    local item name dst src dst_src
    for item in \
        "opencode-local-broker|$LOCAL_BROKER_BIN|/usr/local/lib/opencode/local-broker" \
        "opencode-gui|$LOCAL_GUI_BIN|/usr/local/lib/opencode/opencode-gui" \
        "opencode-tunnel-daemon|$LOCAL_TUNNEL_DAEMON_BIN|/usr/local/lib/opencode/tunnel-daemon"; do
        IFS='|' read -r name dst dst_src <<<"$item"
        src=""
        [ "$name" = "opencode-local-broker" ] && src="$built"
        [ "$name" = "opencode-gui" ] && src="$built_gui"
        [ "$name" = "opencode-tunnel-daemon" ] && src="$built_tunnel"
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
    if [ ! -x "$LOCAL_TUNNEL_DAEMON_BIN" ]; then
        warn "no tunnel daemon binary available (cargo missing and no server copy); llm-tunnel may be unavailable"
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

    install -m 0755 "$SCRIPT_DIR/client/bin/opencode-local-broker-ensure" "$LOCAL_BROKER_ENSURE"
    install -m 0755 "$SCRIPT_DIR/client/bin/opencode-local-broker-tunnel" "$LOCAL_BROKER_TUNNEL"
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

ensure_ssh_known_host() {
    local host="$SERVER"
    local kh="$SSH_DIR/known_hosts"
    local keys_tmp match_tmp fp line
    local pin="${LLM_SSH_HOST_KEY_FINGERPRINT:-}"

    mkdir -p "$SSH_DIR"; chmod 700 "$SSH_DIR"

    if [ -f "$kh" ] && ssh-keygen -F "$host" -f "$kh" >/dev/null 2>&1; then
        log "SSH host key for $host already trusted in $kh"
        return 0
    fi

    if ! have ssh-keyscan; then
        warn "ssh-keyscan not found; cannot pre-trust SSH host key for $host (the tunnel may fail with 'Host key verification failed')"
        return 0
    fi

    keys_tmp="$(mktemp)"
    ssh-keyscan -T 10 "$host" 2>/dev/null | awk 'NF >= 3 && $1 !~ /^#/ { print }' >"$keys_tmp" || true
    if [ ! -s "$keys_tmp" ]; then
        rm -f "$keys_tmp"
        warn "could not fetch SSH host key for $host; the tunnel may fail with 'Host key verification failed' until this succeeds (re-run install.sh once $host is reachable)"
        return 0
    fi

    if [ -n "$pin" ]; then
        match_tmp="$(mktemp)"
        while IFS= read -r line; do
            fp="$(printf '%s\n' "$line" | ssh-keygen -lf - 2>/dev/null | awk '{print $2}')"
            if [ "$fp" = "$pin" ]; then
                printf '%s\n' "$line" >>"$match_tmp"
            fi
        done <"$keys_tmp"
        if [ ! -s "$match_tmp" ]; then
            warn "SSH host key for $host does not match pinned fingerprint $pin; refusing to trust it"
            while IFS= read -r line; do
                fp="$(printf '%s\n' "$line" | ssh-keygen -lf - 2>/dev/null || true)"
                [ -n "$fp" ] && warn "  offered: $fp"
            done <"$keys_tmp"
            rm -f "$keys_tmp" "$match_tmp"
            return 0
        fi
        mv "$match_tmp" "$keys_tmp"
    fi

    [ -f "$kh" ] || : >"$kh"
    if [ -s "$kh" ] && [ -n "$(tail -c 1 "$kh" 2>/dev/null)" ]; then
        printf '\n' >>"$kh"
    fi
    cat "$keys_tmp" >>"$kh"
    chmod 644 "$kh"
    while IFS= read -r line; do
        fp="$(printf '%s\n' "$line" | ssh-keygen -lf - 2>/dev/null || true)"
        [ -n "$fp" ] && log "trusted SSH host key for $host: $fp"
    done <"$keys_tmp"
    rm -f "$keys_tmp"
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
