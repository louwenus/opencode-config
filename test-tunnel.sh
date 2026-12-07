#!/bin/sh
# test-tunnel.sh - verify the remote llama.cpp API through the SSH tunnel.
#
# Run ./tunnel.sh in another terminal first.
#   ./test-tunnel.sh
#   LLM_TUNNEL_LOCAL_PORT=18080 KEY_FILE=~/.config/opencode/local.key ./test-tunnel.sh
set -eu

BASE=${LLM_BASE_URL:-http://127.0.0.1:${LLM_TUNNEL_LOCAL_PORT:-18080}}
KEY_FILE=${KEY_FILE:-$HOME/.config/opencode/local.key}

printf 'base: %s\n' "$BASE"

code=$(curl -s -o /dev/null -m 10 -w '%{http_code}' "$BASE/v1/models" 2>/dev/null) || true
[ -n "$code" ] || code=000
printf 'without key: HTTP %s (401 expected)\n' "$code"

if [ ! -r "$KEY_FILE" ]; then
    echo "key file not readable: $KEY_FILE" >&2
    echo "copy it from the server:" >&2
    echo "  scp ${LLM_TUNNEL_HOST:-deserts.mwaaa.fr}:~/.config/opencode/local.key ~/.config/opencode/local.key" >&2
    exit 1
fi

echo
echo "models:"
curl -sS -m 30 -H "Authorization: Bearer $(cat "$KEY_FILE")" "$BASE/v1/models" |
    sed 's/},{/},\n{/g' | sed -n '1,40p'

echo
echo "chat completion:"
curl -sS -m 120 -H "Authorization: Bearer $(cat "$KEY_FILE")" \
    -H 'Content-Type: application/json' \
    "$BASE/v1/chat/completions" \
    -d '{"model":"gemma-4-12b-it-qat-q4_0","messages":[{"role":"user","content":"Reply with exactly: OK"}],"max_tokens":48,"temperature":0}' |
    sed 's/,"/,\n  "/g' | sed -n '1,40p'
