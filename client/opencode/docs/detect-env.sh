#!/bin/sh
# Print compact, on-demand environment facts for OpenCode agents.
set -u

host=$(hostname 2>/dev/null || uname -n 2>/dev/null || printf 'unknown')
user=$(id -un 2>/dev/null || printf 'unknown')
kernel=$(uname -srm 2>/dev/null || printf 'unknown')

os="linux"
if [ -r /etc/os-release ]; then
    os=$(. /etc/os-release 2>/dev/null; printf '%s' "${ID:-${NAME:-linux}}")
elif [ "$(uname -s 2>/dev/null)" = "Darwin" ]; then
    os="macos"
fi

pkg="unknown"
for manager in pacman apt-get dnf apk xbps-install zypper emerge brew; do
    if command -v "$manager" >/dev/null 2>&1; then
        pkg="$manager"
        break
    fi
done

init="unknown"
if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    init="systemd"
elif command -v rc-service >/dev/null 2>&1 && [ -d /etc/init.d ]; then
    init="openrc"
elif command -v launchctl >/dev/null 2>&1; then
    init="launchd"
fi

printf 'host=%s\n' "$host"
printf 'user=%s\n' "$user"
printf 'os=%s\n' "$os"
printf 'kernel=%s\n' "$kernel"
printf 'pkg=%s\n' "$pkg"
printf 'init=%s\n' "$init"
if [ -n "${OPENCODE_LAUNCHER_USER:-}" ]; then
    printf 'launcher=1\n'
    printf 'launcher_user=%s\n' "$OPENCODE_LAUNCHER_USER"
else
    printf 'launcher=0\n'
fi
