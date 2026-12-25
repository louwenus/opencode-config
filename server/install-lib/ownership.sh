# Ownership helpers shared by install.sh and install-server.sh.
# shellcheck shell=bash

# fix_llm_ownership WHY PATH...
#
# Recursively change ownership of existing paths to llm:llm without following
# symlinks or entering descendant mount points. Runtime state directories under
# llm's home can contain user-only FUSE mounts (for example gvfs or the
# document portal inside a sandboxed XDG_RUNTIME_DIR); plain chown -R fails on
# those even when run as root. If python3 is unavailable, fall back to chown
# restricted to the target filesystem and ignore inaccessible entries.
fix_llm_ownership() {
    local why="$1"
    shift
    [ "$#" -gt 0 ] || return 0

    if command -v python3 >/dev/null 2>&1; then
        run_root "$why" python3 - "$@" <<'PY'
import grp
import os
import pwd
import stat
import sys

try:
    uid = pwd.getpwnam("llm").pw_uid
    gid = grp.getgrnam("llm").gr_gid
except KeyError as exc:
    print(f"warning: cannot resolve llm user/group: {exc}", file=sys.stderr)
    sys.exit(0)


def decode_mount_path(raw):
    out = bytearray()
    i = 0
    while i < len(raw):
        if raw[i] == 0x5C and i + 3 < len(raw):
            digits = raw[i + 1 : i + 4]
            if all(0x30 <= digit <= 0x37 for digit in digits):
                out.append(int(digits, 8))
                i += 4
                continue
        out.append(raw[i])
        i += 1
    return os.fsdecode(bytes(out))


def descendant_mounts(root):
    prefix = "/" if root == "/" else root.rstrip("/") + "/"
    mounts = set()
    try:
        with open("/proc/self/mountinfo", "rb") as fh:
            for line in fh:
                fields = line.split()
                if len(fields) < 5:
                    continue
                mount = os.path.normpath(decode_mount_path(fields[4]))
                if mount != root and mount.startswith(prefix):
                    mounts.add(mount)
    except OSError:
        pass
    return mounts


def chown_tree(root, mounts):
    if not os.path.lexists(root):
        return 0
    failures = 0
    stack = [root]
    while stack:
        path = stack.pop()
        if path in mounts:
            continue
        try:
            st = os.lstat(path)
        except FileNotFoundError:
            continue
        except OSError as exc:
            print(f"warning: cannot inspect {path}: {exc}", file=sys.stderr)
            failures += 1
            continue
        try:
            os.lchown(path, uid, gid)
        except FileNotFoundError:
            continue
        except OSError as exc:
            print(f"warning: cannot change owner of {path}: {exc}", file=sys.stderr)
            failures += 1
        if stat.S_ISDIR(st.st_mode):
            try:
                with os.scandir(path) as entries:
                    stack.extend(entry.path for entry in entries)
            except FileNotFoundError:
                pass
            except OSError as exc:
                print(f"warning: cannot read directory {path}: {exc}", file=sys.stderr)
                failures += 1
    return failures


failures = 0
for target in sys.argv[1:]:
    root = os.path.abspath(target)
    failures += chown_tree(root, descendant_mounts(root))
if failures:
    print(
        f"warning: could not change ownership for {failures} entries; continuing",
        file=sys.stderr,
    )
PY
    else
        run_root "$why" sh -c '
            for d in "$@"; do
                if [ -e "$d" ]; then
                    chown -R --one-file-system llm:llm "$d" 2>/dev/null || true
                fi
            done
        ' _ "$@"
    fi
}
