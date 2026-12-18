# Base package checks/installation (sourced by install.sh and server/install-server.sh).
# shellcheck shell=bash

base_log() {
    if declare -F log >/dev/null 2>&1; then
        log "$@"
    else
        printf '[install] %s\n' "$*"
    fi
}

base_warn() {
    printf '[install] WARNING: %s\n' "$*" >&2
}

base_have() {
    command -v "$1" >/dev/null 2>&1
}

base_confirm() {
    local prompt="$1" reply=""
    if [ ! -t 0 ]; then
        base_warn "confirmation required but stdin is not a TTY; skipping: $prompt"
        return 1
    fi
    read -r -p "$prompt [y/N] " reply || reply=""
    case "$reply" in
        [yY]|[yY][eE][sS]) return 0 ;;
        *) return 1 ;;
    esac
}

base_real_opencode_ok() {
    if [ -x /usr/bin/opencode ]; then
        return 0
    fi
    local cmd real
    cmd="$(command -v opencode 2>/dev/null || true)"
    [ -n "$cmd" ] || return 1
    real="$(readlink -f "$cmd" 2>/dev/null || printf '%s' "$cmd")"
    [ "$real" != "/usr/local/bin/opencode" ] && return 0
    local lhome
    lhome="$(getent passwd llm 2>/dev/null | cut -d: -f6 || true)"
    [ -n "$lhome" ] && [ -x "$lhome/.opencode/bin/opencode" ] && return 0
    return 1
}

base_install_packages() {
    local mgr="$1"
    shift
    local dry="${DRY_RUN:-0}"
    local -a cmd
    case "$mgr" in
        pacman) cmd=(pacman -Syu --needed "$@") ;;
        apt) cmd=(apt-get install -y "$@") ;;
        dnf) cmd=(dnf install -y "$@") ;;
        apk) cmd=(apk add "$@") ;;
        *) base_warn "unknown package manager '$mgr'; install manually: $*"; return 1 ;;
    esac
    if [ "$dry" -eq 1 ]; then
        base_log "dry-run: would run package manager command: ${cmd[*]}"
        return 0
    fi
    if [ "$(id -u)" -ne 0 ] && ! command -v sudo >/dev/null 2>&1; then
        base_warn "sudo is missing; install these base packages manually: $*"
        return 1
    fi
    if [ "$mgr" = pacman ]; then
        base_log "pacman installation requires a full system upgrade to avoid partial-upgrade breakage"
        if ! base_confirm "Run '${cmd[*]}' (full system upgrade)?"; then
            base_warn "package installation declined; install manually: ${cmd[*]}"
            return 1
        fi
    elif ! base_confirm "Run '${cmd[*]}'?"; then
        base_warn "package installation declined; install manually: ${cmd[*]}"
        return 1
    fi
    base_log "installing missing base packages ($mgr): $*"
    if declare -F run_root >/dev/null 2>&1; then
        run_root "install missing base packages ($*)" "${cmd[@]}"
    elif [ "$(id -u)" -eq 0 ]; then
        "${cmd[@]}"
    else
        sudo "${cmd[@]}"
    fi
}


# Try to install a single package from the configured distro repositories if
# it is actually available there. Returns 0 when the command exists afterwards.
base_try_repo_package() {
    local pkg="$1" mgr=""
    if base_have "$pkg"; then
        return 0
    fi
    if base_have pacman && pacman -Si "$pkg" >/dev/null 2>&1; then
        mgr=pacman
    elif base_have apt-get && apt-cache show "$pkg" >/dev/null 2>&1; then
        mgr=apt
    elif base_have dnf && dnf list --available "$pkg" >/dev/null 2>&1; then
        mgr=dnf
    elif base_have apk && apk search -e "$pkg" >/dev/null 2>&1; then
        mgr=apk
    else
        return 1
    fi
    base_log "trying repository package $pkg via $mgr"
    if base_install_packages "$mgr" "$pkg"; then
        hash -r 2>/dev/null || true
        base_have "$pkg"
        return $?
    fi
    return 1
}

ensure_base_packages() {
    local mgr="" have_pm=0
    if base_have pacman; then mgr=pacman; have_pm=1
    elif base_have apt-get; then mgr=apt; have_pm=1
    elif base_have dnf; then mgr=dnf; have_pm=1
    elif base_have apk; then mgr=apk; have_pm=1
    fi

    local -a pkgs=()
    base_add() {
        local p="$1" existing
        for existing in ${pkgs[@]+"${pkgs[@]}"}; do
            [ "$existing" = "$p" ] && return 0
        done
        pkgs+=("$p")
    }

    local need_opencode=0 need_rtk=0
    base_real_opencode_ok || need_opencode=1
    base_have rtk || need_rtk=1

    local missing_cmds=() name
    for name in git ssh scp ssh-keygen ssh-add curl python3 sudo setsid findmnt tar awk sed grep stat install useradd usermod; do
        base_have "$name" || missing_cmds+=("$name")
    done
    local m
    for m in ${missing_cmds[@]+"${missing_cmds[@]}"}; do
        case "$m" in
            git)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add git ;;
                    *) base_warn "git is missing" ;;
                esac
                ;;
            ssh|scp|ssh-keygen|ssh-add)
                case "$mgr" in
                    pacman) base_add openssh ;;
                    apt) base_add openssh-client ;;
                    dnf) base_add openssh-clients ;;
                    apk) base_add openssh-client ;;
                    *) base_warn "OpenSSH client is missing" ;;
                esac
                ;;
            curl)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add curl ;;
                    *) base_warn "curl is missing" ;;
                esac
                ;;
            python3)
                case "$mgr" in
                    pacman) base_add python ;;
                    apt|dnf|apk) base_add python3 ;;
                    *) base_warn "python3 is missing" ;;
                esac
                ;;
            sudo)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add sudo ;;
                    *) base_warn "sudo is missing; bootstrap it before rerunning" ;;
                esac
                ;;
            setsid|findmnt)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add util-linux ;;
                    *) base_warn "$m is missing (util-linux)" ;;
                esac
                ;;
            tar)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add tar ;;
                    *) base_warn "tar is missing" ;;
                esac
                ;;
            awk)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add gawk ;;
                    *) base_warn "awk is missing" ;;
                esac
                ;;
            sed)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add sed ;;
                    *) base_warn "sed is missing" ;;
                esac
                ;;
            grep)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add grep ;;
                    *) base_warn "grep is missing" ;;
                esac
                ;;
            stat|install)
                case "$mgr" in
                    pacman|apt|dnf|apk) base_add coreutils ;;
                    *) base_warn "coreutils ($m) is missing" ;;
                esac
                ;;
            useradd|usermod)
                case "$mgr" in
                    pacman) base_add shadow ;;
                    apt) base_add passwd ;;
                    dnf) base_add shadow-utils ;;
                    apk) base_add shadow ;;
                    *) base_warn "shadow account tools are missing" ;;
                esac
                ;;
        esac
    done

    if [ "$need_opencode" -eq 1 ]; then
        if [ "$mgr" = pacman ] && pacman -Si opencode >/dev/null 2>&1; then
            base_add opencode
        else
            base_warn "OpenCode binary is missing; install the 'opencode' package (or official installer) manually"
        fi
    fi

    if [ "$need_rtk" -eq 1 ]; then
        if [ "$mgr" = pacman ] && pacman -Si rtk >/dev/null 2>&1; then
            base_add rtk
        else
            base_warn "rtk is missing; install the 'rtk' package (AUR: yay/paru -S rtk, or upstream)"
        fi
    fi

    if [ ${#pkgs[@]} -gt 0 ]; then
        if [ "$have_pm" -eq 1 ]; then
            base_install_packages "$mgr" "${pkgs[@]}" || base_warn "one or more base package installations failed; continuing"
        else
            base_warn "no supported package manager found; install missing base packages manually: ${pkgs[*]}"
        fi
    fi

    # rtk is commonly an AUR/foreign package on Artix/Arch. Try a configured AUR
    # helper when it is still missing, but never fail the installer over it.
    if [ "$need_rtk" -eq 1 ] && ! base_have rtk; then
        local aur=""
        if [ "$mgr" = pacman ]; then
            if base_have yay; then aur=yay; elif base_have paru; then aur=paru; fi
        fi
        if [ -n "$aur" ]; then
            local dry="${DRY_RUN:-0}"
            if [ "$dry" -eq 1 ]; then
                base_log "dry-run: would install rtk via $aur: $aur -S --needed rtk"
            elif base_confirm "Install rtk from the AUR via '$aur -S --needed rtk'?"; then
                base_log "installing rtk via $aur"
                "$aur" -S --needed rtk || base_warn "could not install rtk via $aur; install it manually"
            else
                base_warn "rtk installation via $aur declined; install it manually"
            fi
        fi
    fi

    if ! base_real_opencode_ok; then
        base_warn "OpenCode binary is still missing; model/TUI commands will not work until installed"
    fi
    if ! base_have rtk; then
        base_warn "rtk is still missing; the RTK OpenCode plugin will pass commands through without token rewrites"
    fi
}
