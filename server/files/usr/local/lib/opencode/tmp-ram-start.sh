#!/bin/sh
# Make /tmp a RAM-backed tmpfs while preserving the disk directory as
# /var/tmp/tmp-shadow.  tmpfs pages spill to zram/swap under memory pressure
# (normal Linux swap behaviour; zram has the higher priority).
set -eu

TMP_SIZE=${TMP_RAM_SIZE:-50%}
SHADOW=/var/tmp/tmp-shadow

if findmnt -n -o FSTYPE /tmp 2>/dev/null | grep -qx tmpfs; then
    exit 0
fi

mkdir -p "$SHADOW"
if ! mountpoint -q "$SHADOW"; then
    mount --bind /tmp "$SHADOW"
fi
mount -t tmpfs -o "rw,nosuid,nodev,size=$TMP_SIZE,mode=1777" tmpfs /tmp
chmod 1777 /tmp
