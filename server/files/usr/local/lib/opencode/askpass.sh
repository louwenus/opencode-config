#!/bin/sh
# sudo askpass helper for the OpenCode broker. Runs as the launcher user.
# $1 is sudo's prompt text.
prompt=${1:-"Password:"}

# Prefer the launcher's local graphical broker (native dialog on the client,
# forwarded over SSH). Exit 2 means unavailable -> try local GUI/TTY fallback.
client=${OPENCODE_ASKPASS_CLIENT:-/usr/local/lib/opencode/askpass-client}
if [ -x "$client" ]; then
    answer=$("$client" "$prompt" 2>/dev/null)
    rc=$?
    if [ "$rc" -eq 0 ]; then
        printf '%s\n' "$answer"
        exit 0
    fi
    if [ "$rc" -eq 1 ]; then
        exit 1
    fi
fi

try_gui() {
    [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ] || return 2
    for tool in zenity kdialog yad; do
        command -v "$tool" >/dev/null 2>&1 || continue
        err=$(mktemp 2>/dev/null) || err=/dev/null
        case "$tool" in
            zenity)
                zenity --password --title="sudo authentication" --text="$prompt" 2>"$err"
                ;;
            kdialog)
                kdialog --password "$prompt" 2>"$err"
                ;;
            yad)
                yad --entry --hide-text --title="sudo authentication" --text="$prompt" 2>"$err"
                ;;
        esac
        rc=$?
        if [ "$rc" -eq 0 ]; then
            [ "$err" = /dev/null ] || rm -f "$err"
            return 0
        fi
        if grep -qiE 'cannot open display|failed to open display|gtk-warning|wayland' "$err" 2>/dev/null; then
            [ "$err" = /dev/null ] || rm -f "$err"
            continue
        fi
        [ "$err" = /dev/null ] || rm -f "$err"
        return 1
    done
    return 2
}

try_gui
rc=$?
if [ "$rc" -eq 0 ]; then
    exit 0
fi
if [ "$rc" -eq 1 ]; then
    exit 1
fi

tty=${OPENCODE_ASKPASS_TTY:-}
if [ -z "$tty" ] || [ ! -r "$tty" ]; then
    tty=$(tty 2>/dev/null || true)
fi
for candidate in "$tty" /dev/tty; do
    [ -n "$candidate" ] && [ -r "$candidate" ] || continue
    printf '%s' "$prompt" >"$candidate"
    stty -echo <"$candidate" 2>/dev/null || true
    IFS= read -r password <"$candidate"
    stty echo <"$candidate" 2>/dev/null || true
    printf '\n' >"$candidate"
    printf '%s\n' "$password"
    exit 0
done
exit 1
