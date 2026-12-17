# Optional zram/swapfile and RAM-backed /tmp setup (sourced by install.sh).
# shellcheck shell=bash
has_any_swap() {
    [ -n "$(swapon --show --noheadings 2>/dev/null)" ]
}

has_zram_active() {
    swapon --show=NAME --noheadings 2>/dev/null | grep -qE '^/dev/zram[0-9]+'
}

has_swapfile_active() {
    swapon --show=NAME --noheadings 2>/dev/null | grep -qx '/swapfile'
}

valid_swap_size() {
    [[ "${1:-}" =~ ^[1-9][0-9]*[MG]$ ]]
}

create_zram() {
    local size="$1"
    if ! valid_swap_size "$size"; then
        warn "invalid zram size '$size' (use e.g. 4G or 2048M)"
        return 1
    fi
    local init_repo="$SCRIPT_DIR/server/files"
    local conf_tmp
    conf_tmp="$(mktemp)"
    cat >"$conf_tmp" <<EOF
# zram compressed swap (managed by opencode-config)
ZRAM_SIZE="$size"
ZRAM_ALGORITHM="zstd"
ZRAM_PRIORITY="100"
ZRAM_DEVICE="/dev/zram0"
EOF
    run_root "create /etc/conf.d directory" install -d -m 0755 /etc/conf.d
    run_root "install zram config" install -m 0644 -o root -g root "$conf_tmp" /etc/conf.d/zram
    rm -f "$conf_tmp"

    if [ -d /run/systemd/system ]; then
        run_root "install zram helper scripts" install -d -m 0755 /usr/local/lib/opencode
        run_root "install zram start script" install -m 0755 "$init_repo/usr/local/lib/opencode/zram-start.sh" /usr/local/lib/opencode/zram-start.sh
        run_root "install zram stop script" install -m 0755 "$init_repo/usr/local/lib/opencode/zram-stop.sh" /usr/local/lib/opencode/zram-stop.sh
        run_root "install zram systemd unit" install -m 0644 "$init_repo/etc/systemd/system/zram-swap.service" /etc/systemd/system/zram-swap.service
        run_root "reload systemd" systemctl daemon-reload
        if ! run_root "enable zram-swap at boot" systemctl enable zram-swap.service; then
            warn "could not enable zram-swap.service"
        fi
        if run_root "start zram-swap now" systemctl start zram-swap.service; then
            log "zram swap configured (${size}, zstd) and started via zram-swap.service"
        else
            warn "could not start zram-swap.service now; it is configured for next boot"
        fi
    elif have rc-service; then
        run_root "install zram OpenRC service" install -m 0755 "$init_repo/etc/init.d/zram" /etc/init.d/zram
        if ! run_root "enable zram at boot" rc-update add zram boot; then
            warn "could not add zram to the boot runlevel"
        fi
        if run_root "start zram now" rc-service zram start; then
            log "zram swap configured (${size}, zstd) and started via rc-service zram"
        else
            warn "could not start zram now; it is configured for next boot"
        fi
    else
        warn "unknown init system; zram was not configured"
        return 1
    fi
    has_zram_active
}

create_swapfile() {
    local size="${1:-${OPENCODE_SWAPFILE_SIZE:-4G}}"
    if ! valid_swap_size "$size"; then
        warn "invalid swapfile size '$size' (use e.g. 4G or 2048M)"
        return 1
    fi
    local mb
    if [[ "$size" =~ ^([0-9]+)G$ ]]; then
        mb=$((BASH_REMATCH[1] * 1024))
    else
        mb=${size%M}
    fi
    if [ -e /swapfile ]; then
        if [ ! -f /swapfile ] || [ -L /swapfile ]; then
            warn "/swapfile exists but is not a regular file; refusing to touch it"
            return 1
        fi
        if has_swapfile_active; then
            log "/swapfile is already active swap"
            return 0
        fi
        if [ -t 0 ] && ask_yes_default "Existing inactive /swapfile found. Remove and recreate it?"; then
            run_root "remove inactive old /swapfile" rm -f /swapfile
        else
            warn "/swapfile already exists but is not active; refusing to overwrite it"
            return 1
        fi
    fi
    local avail_kb needed_kb
    avail_kb="$(df -Pk / 2>/dev/null | awk 'NR==2 {print $4}')"
    needed_kb=$((mb * 1024))
    if [ -n "${avail_kb:-}" ] && [ "$avail_kb" -lt $((needed_kb + 524288)) ]; then
        warn "not enough free space on / for a ${size} swapfile (keep at least 512 MiB headroom)"
        return 1
    fi
    local fstype
    fstype="$(findmnt -n -o FSTYPE -T / 2>/dev/null || true)"
    if [ "$fstype" = "btrfs" ]; then
        log "btrfs detected: clearing compression and setting NOCOW (chattr +C) before allocating"
        if ! run_root "create empty swapfile" touch /swapfile; then
            warn "could not create /swapfile"
            return 1
        fi
        if have btrfs; then
            # A compression property (explicit or inherited) makes chattr +C
            # fail with EOPNOTSUPP; clear it on the empty file first.
            if ! run_root "clear compression property on /swapfile" \
                btrfs property set /swapfile compression "" 2>/dev/null; then
                if ! run_root "disable compression on /swapfile" \
                    btrfs property set /swapfile compression none 2>/dev/null; then
                    run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
                    warn "could not clear btrfs compression property on /swapfile (install btrfs-progs)"
                    return 1
                fi
            fi
        else
            warn "btrfs command not found; cannot clear compression property before chattr +C"
        fi
        run_root "clear compression flag on /swapfile" chattr -c /swapfile 2>/dev/null || true
        if ! run_root "disable COW on /swapfile (required for btrfs swapfiles)" chattr +C /swapfile; then
            run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
            warn "chattr +C failed on /swapfile; btrfs swapfiles require no compression + NOCOW (install e2fsprogs/chattr and btrfs-progs)"
            return 1
        fi
    fi
    log "creating a ${size} swapfile at /swapfile for tmpfs spill"
    if ! run_root "allocate ${size} swapfile" fallocate -l "$size" /swapfile 2>/dev/null; then
        if ! run_root "allocate ${size} swapfile with dd" dd if=/dev/zero of=/swapfile bs=1M count="$mb" status=none; then
            run_root "remove incomplete /swapfile" rm -f /swapfile 2>/dev/null || true
            warn "could not allocate /swapfile"
            return 1
        fi
    fi
    if ! run_root "set swapfile permissions" chmod 600 /swapfile ||
        ! run_root "format swapfile" mkswap /swapfile; then
        run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
        warn "could not format /swapfile"
        return 1
    fi
    if ! run_root "enable swapfile" swapon --priority 10 /swapfile; then
        run_root "remove failed /swapfile" rm -f /swapfile 2>/dev/null || true
        if [ "$fstype" = "btrfs" ]; then
            warn "swapon failed on btrfs /swapfile (requires NOCOW, no compression, and a single-device btrfs profile for the swapfile)"
        else
            warn "could not enable /swapfile"
        fi
        return 1
    fi
    run_root "persist /swapfile in /etc/fstab" sh -c \
        'grep -qE "^/swapfile[[:space:]]" /etc/fstab || printf "/swapfile none swap defaults,pri=10 0 0\n" >> /etc/fstab'
    log "created and enabled /swapfile (${size}, priority 10); it is also listed in /etc/fstab"
    return 0
}

prompt_swapfile_size() {
    local default="${OPENCODE_SWAPFILE_SIZE:-4G}"
    if ! valid_swap_size "$default"; then
        default="4G"
    fi
    if [ ! -t 0 ]; then
        printf '%s\n' "$default"
        return 0
    fi
    local reply
    while :; do
        if ! read -r -p "Swapfile size (e.g. 4G or 2048M) [$default]: " reply; then
            printf '%s\n' "$default"
            return 0
        fi
        [ -n "$reply" ] || reply="$default"
        if valid_swap_size "$reply"; then
            printf '%s\n' "$reply"
            return 0
        fi
        warn "invalid swapfile size '$reply' (use a number followed by G or M)"
    done
}

setup_swap_devices() {
    local zram_size="${OPENCODE_ZRAM_SIZE:-4G}"
    if has_zram_active; then
        log "zram swap is already active"
    elif [ -t 0 ]; then
        if ask_yes_default "Create compressed zram swap (${zram_size}, zstd, priority 100)?"; then
            create_zram "$zram_size" || warn "zram setup failed"
        fi
    else
        warn "no zram swap active; skipping zram prompt (non-interactive)"
    fi

    if has_swapfile_active; then
        log "/swapfile is already active swap"
    elif [ -t 0 ]; then
        if ask_yes_default "Create and enable a disk swapfile at /swapfile (fallback after zram)?"; then
            local swap_size
            swap_size="$(prompt_swapfile_size)"
            create_swapfile "$swap_size" || warn "swapfile setup failed"
        fi
    else
        warn "no /swapfile swap active; skipping swapfile prompt (non-interactive)"
    fi

    has_any_swap
}

configure_tmp_ram() {
    local fstype init_repo
    fstype="$(findmnt -n -o FSTYPE /tmp 2>/dev/null || true)"
    if [ "$fstype" = "tmpfs" ]; then
        log "/tmp is already RAM-backed (tmpfs)"
        if ! setup_swap_devices; then
            warn "no zram/swap is configured; tmpfs /tmp cannot spill under pressure"
        fi
        return 0
    fi
    if ! setup_swap_devices; then
        warn "refusing to make /tmp tmpfs without a spill target (zram/swap)"
        return 0
    fi
    init_repo="$SCRIPT_DIR/server/files"
    if [ -d /run/systemd/system ]; then
        run_root "install tmp-ram helper scripts" install -d -m 0755 /usr/local/lib/opencode
        run_root "install tmp-ram start script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-start.sh" /usr/local/lib/opencode/tmp-ram-start.sh
        run_root "install tmp-ram stop script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-stop.sh" /usr/local/lib/opencode/tmp-ram-stop.sh
        run_root "install tmp-ram systemd unit" install -m 0644 "$init_repo/etc/systemd/system/tmp-ram.service" /etc/systemd/system/tmp-ram.service
        run_root "reload systemd" systemctl daemon-reload
        run_root "enable tmp-ram at boot" systemctl enable tmp-ram.service
        log "configured tmp-ram.service (next boot; shadow at /var/tmp/tmp-shadow)"
    elif have rc-service; then
        run_root "install tmp-ram helper scripts" install -d -m 0755 /usr/local/lib/opencode
        run_root "install tmp-ram start script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-start.sh" /usr/local/lib/opencode/tmp-ram-start.sh
        run_root "install tmp-ram stop script" install -m 0755 "$init_repo/usr/local/lib/opencode/tmp-ram-stop.sh" /usr/local/lib/opencode/tmp-ram-stop.sh
        run_root "install tmp-ram OpenRC service" install -m 0755 "$init_repo/etc/init.d/tmp-ram" /etc/init.d/tmp-ram
        run_root "enable tmp-ram at boot" rc-update add tmp-ram boot
        log "configured OpenRC tmp-ram (next boot; shadow at /var/tmp/tmp-shadow)"
    else
        warn "unknown init system; not configuring /tmp"
    fi
}
