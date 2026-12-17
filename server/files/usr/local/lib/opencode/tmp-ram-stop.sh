#!/bin/sh
set -eu
umount /tmp 2>/dev/null || true
umount /var/tmp/tmp-shadow 2>/dev/null || true
