# Remote per-user repo/config bootstrap (sourced by install.sh).
# shellcheck shell=bash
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

    local remote_args
    remote_args="--no-local-llm --no-tmp --server $(single_quote "$SERVER")"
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
