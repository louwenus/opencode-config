#!/bin/sh
# tunnel.sh - reach this box's llama.cpp server and SearXNG from another machine.
#
# Both services are bound to 127.0.0.1 only. This script forwards a local
# port to each over SSH, so the APIs stay private and the bearer key never
# crosses the network in clear text.
#
#   ./tunnel.sh                 # forward 8080 (llama.cpp) + 8888 (SearXNG)
#   ./tunnel.sh check           # is the tunnel answering? (401 = up, needs key)
#   LLM_TUNNEL_HOST=my.host ./tunnel.sh
#   LLM_TUNNEL_HOST=mwaserv ./tunnel.sh   # any ~/.ssh/config alias works too
#
# Env overrides:
#   LLM_TUNNEL_HOST        ssh destination or ~/.ssh/config alias
#                          (default deserts.mwaaa.fr)
#   LLM_TUNNEL_USER        ssh user             (default: your ssh config)
#   LLM_TUNNEL_LOCAL_PORT  local listen port    (default 8080, matches opencode.json)
#   LLM_TUNNEL_REMOTE_HOST remote target host   (default 127.0.0.1)
#   LLM_TUNNEL_REMOTE_PORT remote target port   (default 8080)
#   LLM_TUNNEL_SEARCH_LOCAL_PORT  local SearXNG listen port (default 8888, matches opencode.json)
#   LLM_TUNNEL_SEARCH_REMOTE_PORT remote SearXNG port       (default 8888)
#   LLM_TUNNEL_REQUIRED_AGENT_KEY_FINGERPRINT
#                          if set, only attempt ssh when this key is in agent
set -eu

HOST=${LLM_TUNNEL_HOST:-deserts.mwaaa.fr}
USER=${LLM_TUNNEL_USER:-}
LOCAL_PORT=${LLM_TUNNEL_LOCAL_PORT:-8080}
REMOTE_HOST=${LLM_TUNNEL_REMOTE_HOST:-127.0.0.1}
REMOTE_PORT=${LLM_TUNNEL_REMOTE_PORT:-8080}
SEARCH_LOCAL_PORT=${LLM_TUNNEL_SEARCH_LOCAL_PORT:-8888}
SEARCH_REMOTE_PORT=${LLM_TUNNEL_SEARCH_REMOTE_PORT:-8888}
REQUIRED_AGENT_KEY_FINGERPRINT=${LLM_TUNNEL_REQUIRED_AGENT_KEY_FINGERPRINT:-SHA256:9aUpCfcpbQap4JnigGEgw6WjwmY8c5CUKoRRdlz4CAg}

DEST=$HOST
[ -n "$USER" ] && DEST="$USER@$HOST"

usage() {
    sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'
}

case "${1:-}" in
    -h|--help|help)
        usage
        exit 0
        ;;
    check)
        # llama.cpp answers 401 without a key, which proves the tunnel is up.
        code=$(curl -s -o /dev/null -m 5 -w '%{http_code}' \
            "http://127.0.0.1:$LOCAL_PORT/v1/models" 2>/dev/null) || true
        [ -n "$code" ] || code=000
        case "$code" in
            401) echo "tunnel up: 127.0.0.1:$LOCAL_PORT -> $DEST:$REMOTE_HOST:$REMOTE_PORT (401, key required)" ;;
            200) echo "tunnel up: 127.0.0.1:$LOCAL_PORT -> $DEST:$REMOTE_HOST:$REMOTE_PORT (200, no key required?)" ;;
            000) echo "tunnel down: nothing on 127.0.0.1:$LOCAL_PORT" >&2; exit 1 ;;
            *)   echo "tunnel unexpected: HTTP $code on 127.0.0.1:$LOCAL_PORT" >&2; exit 1 ;;
        esac
        exit 0
        ;;
    "") ;;
    *) echo "tunnel.sh: unknown argument '$1' (try --help)" >&2; exit 2 ;;
esac

echo "Forwarding 127.0.0.1:$LOCAL_PORT -> $DEST:$REMOTE_HOST:$REMOTE_PORT (llama.cpp)"
echo "Forwarding 127.0.0.1:$SEARCH_LOCAL_PORT -> $DEST:$REMOTE_HOST:$SEARCH_REMOTE_PORT (SearXNG)"
echo "Leave this running. Ctrl-C to stop."
echo

has_required_agent_key() {
    [ -n "$REQUIRED_AGENT_KEY_FINGERPRINT" ] || return 0
    if ! command -v ssh-add >/dev/null 2>&1; then
        echo "tunnel: ssh-add not found; cannot verify agent key $REQUIRED_AGENT_KEY_FINGERPRINT" >&2
        return 1
    fi
    ids=$(ssh-add -l 2>&1) || {
        echo "tunnel: waiting for ssh-agent key $REQUIRED_AGENT_KEY_FINGERPRINT (agent unavailable/no identities)" >&2
        return 1
    }
    printf '%s\n' "$ids" | grep -Fq "$REQUIRED_AGENT_KEY_FINGERPRINT"
}

fails=0
while :; do
    if ! has_required_agent_key; then
        echo "tunnel: required key not present in ssh-agent; retrying in 10 s (Ctrl-C to stop)" >&2
        sleep 10
        continue
    fi

    rc=0
    ssh -N -T \
        -o BatchMode=yes \
        -o ExitOnForwardFailure=yes \
        -o ServerAliveInterval=5 \
        -o ServerAliveCountMax=2 \
        -o TCPKeepAlive=yes \
        -o ConnectTimeout=10 \
        -L "127.0.0.1:$LOCAL_PORT:$REMOTE_HOST:$REMOTE_PORT" \
        -L "127.0.0.1:$SEARCH_LOCAL_PORT:$REMOTE_HOST:$SEARCH_REMOTE_PORT" \
        "$DEST" || rc=$?
    [ "$rc" -eq 0 ] && break

    # 255 means ssh itself failed (DNS, auth, refused). Retry a couple of
    # times for a flaky link, then stop instead of spamming a bad credential.
    if [ "$rc" -eq 255 ]; then
        fails=$((fails + 1))
        if [ "$fails" -ge 3 ]; then
            echo "tunnel: ssh failed 3 times; waiting for agent/network recovery (retrying in 15 s)" >&2
            fails=0
            sleep 15
            continue
        fi
    else
        fails=0
    fi

    echo "tunnel: ssh exited ($rc); retrying in 5 s (Ctrl-C to stop)" >&2
    sleep 5
done
