#!/bin/sh
set -eu
[ -r /etc/conf.d/zram ] && . /etc/conf.d/zram
ZRAM_DEVICE=${ZRAM_DEVICE:-/dev/zram0}
swapoff "$ZRAM_DEVICE" >/dev/null 2>&1 || true
modprobe -r zram >/dev/null 2>&1 || true
