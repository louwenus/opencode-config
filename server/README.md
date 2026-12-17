# OpenCode llm server setup (one-time)

This directory contains the **privileged, one-time** server-side pieces. They
are intentionally **not** invoked by the client `install.sh`. Run them once per
machine as your normal user, then use the client installer for each user.

The launcher, brokers, native dialog helper, askpass client, run helper and
`sudo` shim are **Rust** programs in `server/rust/`. `install-server.sh` builds
them with cargo and installs the binaries. Rust is installed automatically when needed:

- the `cargo`/`rustc` already in your `PATH`, or
- a user-level rustup installation (never a root-owned cargo build).

If rustup exists but has no default toolchain (the "could not choose a version
of cargo" error), the script installs **nightly** and sets it as *your*
default. Your existing default is then copied to the `llm` account (the exact
toolchain name), so `llm` uses the same default rather than a hard-coded one.
If you have no rustup default at all, nightly is used for both.

## What it installs

| Path | Purpose |
| --- | --- |
| `/usr/local/bin/opencode` | Rust wrapper: human → `llm`; `llm` → real binary |
| `/usr/local/lib/opencode/broker` | Rust per-session approval broker, runs as the launcher |
| `/usr/local/lib/opencode/local-broker` | Rust local approval broker (for clients; copied/built there) |
| `/usr/local/lib/opencode/opencode-gui` | native approval/password dialog (eframe/egui on wgpu, Wayland/X11; no GTK) |
| `/usr/local/lib/opencode/askpass-client` | forwards sudo password prompts to the local broker |
| `/usr/local/lib/opencode/bin/sudo` | Rust `sudo` shim for the `llm` agent |
| `/usr/local/lib/opencode/run-opencode` | Rust helper: switches to `llm`, sets launcher env |
| `/usr/local/lib/opencode/askpass.sh` | visual/TTY sudo password helper |
| `/usr/local/lib/opencode/launcher.md` | agent instructions |
| `/run/opencode` | per-session sockets/tokens; created at boot |
| `/etc/sudoers.d/50-llm` | `%llm ALL=(llm) NOPASSWD: ALL` |
| `tmp-ram` (optional) | RAM-backed `/tmp`, disk shadow at `/var/tmp/tmp-shadow` |

The wrapper starts a broker as the human user, then execs the real OpenCode as
`llm`. The agent's `sudo` shim sends requests to that broker. The broker shows
the exact command and offers **Approve once**, **Deny**, **Accept for 10 min**.
The 10-minute window is separate from sudo's own authentication cache; sudo may
still prompt through the launcher's configured key/touch/password flow.

## Run it

The machine must already have the `llm` user and group. On a new machine, create
them first (manually or with `./install.sh --local-llm`), then run:

```sh
cd ~/remote
./server/install-server.sh
# optional, only if /tmp is not already tmpfs and zram/swap exist:
./server/install-server.sh --configure-tmp
```

Run it as yourself, **not** with `sudo`. Cargo builds as you in
`$HOME/.cache/opencode-llm/target`; the script calls `sudo` only for the
root-owned install steps (binaries, sudo policy, `/run/opencode`, boot files,
and the `llm` config/rustup changes).

The script logs every sudo command and why, backs up changed files under
`/var/backups/opencode/server-<timestamp>`, and validates the sudoers fragment
with `visudo` before installing it. It does not touch the llama-server service.

`--configure-tmp` writes the boot configuration but does **not** mount `/tmp`
immediately; `--force-tmp` skips the check for an existing zram/swap target. The on-disk `/tmp` is bound to `/var/tmp/tmp-shadow` at the next
boot; tmpfs pages then spill to zram first, then to swap, as normal Linux swap
behaviour.

## Per-user setup

1. Ensure the user is in group `llm` (the installer does not change server
   users):
   ```sh
   sudo usermod -aG llm <user>
   ```
   The user must log out and back in before the group is active.
2. On the user's machine, run the client installer:
   ```sh
   cd <repo> && ./install.sh
   ```
   It installs the config locally, fetches the bearer key with
   `sudo -u llm cat /home/llm/.config/opencode/local.key`, checks the
   server-side setup, syncs the same OpenCode config to
   `/home/llm/.config/opencode` on the server (the on-server setup, preserving
   `local.key`/`launcher.md`), and installs/starts the local approval broker.
3. Reconnect normally (no `ssh -X` needed):
   ```sh
   ssh <server>
   ```
   `~/.ssh/config` gets `PermitLocalCommand yes` + `LocalCommand
   ~/.local/bin/opencode-local-broker-ensure` for the server host. Approvals are
   shown by the local broker on the client's display through a reverse
   stream-local SSH forward. If the local broker is unavailable the distant
   broker falls back to its own display/TTY prompt.

## Agent behaviour

The agent is told (via `launcher.md` in `opencode.json` instructions):

- `sudo -u "$OPENCODE_LAUNCHER_USER" -- <cmd>` runs as the launcher.
- `sudo -- <cmd>` runs as root, only if the launcher is in `wheel`.
- The launcher sees the exact command and must approve it.

The shim understands `-u`/`--user`, `-n`/`--non-interactive`, `-p`/`--prompt`,
`-D`/`--chdir`, `-b`/`--background`, `-E`/`--preserve-env`, and `--no-tty`.
`-A`/`-S` are ignored because the broker owns the authentication UX. sudo's
`-T`/`--command-timeout` value is parsed and ignored; the shim does not enforce
a timeout. Dangerous identity/tty options (`-i`, `-s`, `-l`, `-g`, `-U`, ...)
are refused.

Unsupported/dangerous sudo options are refused. The broker reuses unknown
options via `sudo -u <launcher> ...` / `sudo ...` and prints the whole command
in the approval prompt; for a non-wheel launcher, only direct commands are
allowed (harmless `-H`/`--set-home` is ignored).

## Local broker / distant broker approval

The distant per-session broker (running as the launcher on the server) keeps
handling validation and command execution, but asks the launcher's **local**
broker for the decision over a private Unix socket forwarded by SSH:
`/home/<launcher>/.local/state/opencode/local-broker-remote.sock` on the server
maps to `~/.local/state/opencode/local-broker.sock` on the client. The client
`install.sh` builds the local broker, writes
`~/.config/opencode/local-broker.conf`, installs `opencode-local-broker-ensure`
and `opencode-local-broker-tunnel`, and wires the ensure script into the SSH
`Host` block. The local broker only prompts and returns
`approve`/`deny`/`accept10`; it never runs commands. For sudo's password
prompt, `askpass.sh` runs `/usr/local/lib/opencode/askpass-client`, which asks
the local broker for the password over the same forwarded socket and shows the
native `opencode-gui password` dialog (falling back to `zenity`/`kdialog`/`yad`).
Cancelling fails sudo authentication; an unavailable local broker/display
falls back to the server-side GUI/TTY askpass. Set
`OPENCODE_LOCAL_BROKER_DISABLED=1` to bypass it.

## Why not automate this in install.sh?

These are machine-wide, root-owned changes (sudo policy, wrapper in
`/usr/local/bin`, boot services). They live in a separate setup script so the
client installer never silently changes every account on the machine. The
client installer still syncs the per-user OpenCode config into the `llm`
account over SSH (`server/install-llm-config.sh`), clones/syncs the repo on the
server and runs `./install.sh --no-local-llm` there for the current user by
default, and only checks that the privileged pieces exist, printing the command
above if not.

## Testing

For component tests only, the launcher honours `OPENCODE_RUN_DIR`,
`OPENCODE_LIB` and `OPENCODE_SUDO_BIN`, the broker accepts
`--test-approve approve|deny|10min`, and the local broker accepts
`--socket PATH --pid-file PATH --test-approve approve|deny|10min|unavailable`
and `--test-askpass PASSWORD`.
`OPENCODE_LOCAL_BROKER_SOCKET` overrides the socket path and
`OPENCODE_LOCAL_BROKER_DISABLED=1` disables forwarding to the local broker.
These are development overrides; production uses `/run/opencode` and
`/usr/local/lib/opencode`.
