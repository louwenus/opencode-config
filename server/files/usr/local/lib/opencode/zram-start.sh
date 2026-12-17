#!/bin/sh
# Create/configure and enable compressed zram swap (used by systemd zram-swap).
set -eu

[ -r /etc/conf.d/zram ] && . /etc/conf.d/zram
ZRAM_SIZE=${ZRAM_SIZE:-4G}
ZRAM_ALGORITHM=${ZRAM_ALGORITHM:-zstd}
ZRAM_PRIORITY=${ZRAM_PRIORITY:-100}
ZRAM_DEVICE=${ZRAM_DEVICE:-/dev/zram0}

if swapon --show=NAME --noheadings 2>/dev/null | grep -qx "$ZRAM_DEVICE"; then
    exit 0
fi

swapoff "$ZRAM_DEVICE" >/dev/null 2>&1 || true
modprobe -r zram >/dev/null 2>&1 || true
modprobe zram num_devices=1 >/dev/null 2>&1 || modprobe zram >/dev/null 2>&1 || true
if [ ! -e "$ZRAM_DEVICE" ]; then
    echo "zram-start: cannot create $ZRAM_DEVICE" >&2
    exit 1
fi
zramctl --algorithm "$ZRAM_ALGORITHM" --size "$ZRAM_SIZE" "$ZRAM_DEVICE"
mkswap "$ZRAM_DEVICE" >/dev/null 2>&1
swapon --priority "$ZRAM_PRIORITY" "$ZRAM_DEVICE"
