# opencode-config — unified, hostname-aware OpenCode config

One bundle that works unchanged on the GPU box (`deserts.mwaaa.fr`) and on
remote client machines. No env vars, no templating, no manual edits.

Machine topology (deserts / vm / mwanartix, ssh-agent + reachability rules):
see [`HOSTS.md`](HOSTS.md).

Remote clients run **the same agents on the same models** as the GPU box.
The config only ever knows ONE provider — `local` @ `http://127.0.0.1:8080/v1`
— and ONE web search backend — SearXNG @ `http://127.0.0.1:8888/search`:

| host | what answers on `127.0.0.1:8080` | what answers on `127.0.0.1:8888` |
|---|---|---|
| the GPU box | the on-box llama.cpp router (direct) | the on-box SearXNG (direct) |
| any other machine | SSH tunnel (`opencode-tunnel-daemon`) → deserts `127.0.0.1:8080` | SSH tunnel (`opencode-tunnel-daemon`) → deserts `127.0.0.1:8888` |

## How it works

`client/opencode/opencode.json` is static and hostname-independent: one
provider (`local`, models `qwen4-fast` REAP50 32K and `qwen4-precise`
IQ3_XXS 64K — the llama.cpp slot is 65536 tokens and `parallel = 2`),
agents `precise` (default), `bigpickle`, `orchestrator`, `deepseek`, the
local workers `qwen` and `qwen-fast`, and the read-only `verifier`. The router
keeps one model resident (`--models-max 1`): requesting the other one evicts it and
pays a full reload (roughly 1-3 minutes on a cold page cache).

The **llm-tunnel** plugin (auto-loaded from `~/.config/opencode/plugins/`) is
now a thin client: it registers each OpenCode process and starts the shared
per-user `opencode-tunnel-daemon`. The daemon compares `hostname` with
`deserts.mwaaa.fr`, keeps two SSH forwards alive on every other machine
(`127.0.0.1:8080` for llama.cpp and `127.0.0.1:8888` for SearXNG) with
independent supervision, and exits (killing its ssh children) once no
registered OpenCode process remains; on the GPU box it skips itself entirely.
Env overrides: `LLM_TUNNEL_DISABLED=1`, `LLM_TUNNEL_HOST`,
`LLM_TUNNEL_LOCAL_PORT`, `LLM_TUNNEL_REMOTE_PORT`,
`LLM_TUNNEL_SEARCH_LOCAL_PORT`, `LLM_TUNNEL_SEARCH_REMOTE_PORT`, …

### Web search

`opencode.json` sets `websearch.provider: "searxng"` and points the
`opencode-plugin-searxng` plugin at `http://127.0.0.1:8888/search` (the
plugin appends `/search`, giving `/search/search` — the endpoint SearXNG
serves under its `/search` root). On the GPU box that URL is answered
directly; on remote clients the tunnel daemon's `8888` forward makes
SearXNG see the request as coming from `127.0.0.1`, which is on its
limiter's `pass_ip` whitelist — tunneled clients get unlimited,
un-throttled searches with no API key (the plugin cannot send one anyway).

Note: if a server is saved via Settings → Web search on a client, that
saved connection takes precedence over the bundle's `options.url`.

The **host-setup** plugin only logs the detected mode and makes sure the
bearer key exists (see below). It deliberately does NOT rewrite providers,
agents or models at runtime: OpenCode v2.4.x runs plugin transforms before
config-defined entities register, so such edits cannot take effect.

The **config-update** plugin keeps the installed config fresh without
rerunning `install.sh`: on startup it finds the repo checkout
(`$OPENCODE_CONFIG_REPO`, `~/.config/opencode/repo.path`, `~/remote`,
`/home/llm/remote`, or a parent of cwd), copies any `client/opencode` file
whose repo mtime is newer than the installed file (new files are always
copied), leaves per-host files (`local.key`, `repo.path`, `service.json`,
`local-broker.conf`, `llm-tunnel.json`) in place, and merges `opencode.json`
`instructions`. A stale checkout never overwrites a newer
installed file. It also runs a throttled
`git fetch` asynchronously and logs / desktop-notifies when the current branch
is behind its upstream (the repo is not auto-pulled). Configure via
`~/.config/opencode/config-update.json`
(`enabled`, `autoApply`, `autoFetch`, `fetchIntervalHours`, `notify`, `repo`)
or env overrides `OPENCODE_CONFIG_UPDATE_DISABLED=1`,
`OPENCODE_CONFIG_AUTO_UPDATE=0`, `OPENCODE_CONFIG_AUTO_FETCH=0`,
`OPENCODE_CONFIG_REPO=...`. `install.sh` also installs git `post-merge` /
`post-rewrite` hooks that run `server/sync-local-config.sh` after a local
`git pull`/rebase, updating the current user config, the local `llm` config
when accessible, and a `~llm/remote` snapshot readable by `llm`.

Everything is best-effort: failures are logged and OpenCode continues (a
missing key only causes 401s, never a crash).

## Bearer key

llama.cpp on the GPU box requires a Bearer token. The key lives at
`~/.config/opencode/local.key` (chmod 600) and is read by the config via
`{file:...}` at parse time.

1. `install.sh` fetches it when missing, in this order:
   a. already present → use it
   b. copy from this repo's `secrets/local.key`
   c. `ssh deserts.mwaaa.fr 'sudo -u llm cat /home/llm/.config/opencode/local.key'`
      (the user must be in group `llm` on the server)
2. The host-setup plugin repeats the same steps at startup as a safety net.
   If it fetches the key mid-run, OpenCode's config watcher re-reads
   `opencode.json` the moment the key file appears, `{file:...}` resolves,
   and the key is sent within the SAME run — no restart needed
   (verified on v2.4.5, probe run #4: missing key at startup → plugin
   copies it → watcher re-parse → authenticated request → exit 0).

`secrets/` is gitignored, so fresh clones rely on the scp fallback (requires
SSH access to deserts).

## Running OpenCode as llm

On a machine that hosts the `llm` service account, `/usr/local/bin/opencode`
is a small Rust wrapper. A human in group `llm` runs `opencode`; the wrapper
starts a per-session approval broker as that human, then runs the real OpenCode
as `llm`. The agent can ask to run a command as the human who launched it:

```sh
sudo -u "$OPENCODE_LAUNCHER_USER" -- <command...>
```

or as root, when the launcher's sudo rules allow it:

```sh
sudo -- <command...>
```

Other accounts (for example `serv`) are allowed via `sudo -u <user> -- ...`
when the launcher's sudo rules permit it, with the same approval and
authentication path. The broker shows the exact command (not the sudo wrapper
arguments) and offers Approve once / Deny / Accept for 10 min. Commands
requested without an explicit `-D <dir>` run in the launcher's home when the
session cwd (`/home/llm` or `/home/llm/<user>`) is not enterable by the
launcher. When launched in a directory strictly below the launcher's home (but
not the home directory itself), a setuid-root `session-run` helper exposes
just that subtree through a private ID-mapped mount (launcher UID/GID ↔ `llm`
UID/GID), so new files remain launcher-owned while the process still runs as
`llm`; the rest of the home stays hidden inside the session. Launching in the
home directory itself keeps the normal fallback behavior. Sudo's own
authentication (password, forwarded key, fingerprint) is separate and
unchanged.

### Per-workspace OpenCode server, persistent state and shared credentials

Each launch reuses a stable workspace runtime directory under
`/run/opencode/workspaces/<key>` (derived from the launcher UID, canonical cwd
and directory inode). Broker files live in that launcher-owned directory.
Persistent workspace state lives under `/home/llm/sessions/<key>`: the key is
the workspace's `XDG_STATE_HOME`, and `/home/llm/sessions/<key>/data` is its
`XDG_DATA_HOME` (isolating the OpenCode database, sessions, saved
permissions, logs, plugin storage, tool output, snapshots and shell state per
workspace/user). Because `/run` is tmpfs, this state survives reboots, and
because the workspace key includes the launcher UID and the workspace state is
kept even on fallback, a shared service process is not normally reachable by
another launcher user. `/home/llm/sessions` and each workspace directory are
private (`0700`) and owned by `llm`. The launcher reuses a live workspace
broker socket/token there or starts a new persistent broker and atomically
replaces `launcher.json`; `run-opencode` starts the workspace's OpenCode
background service detached with `serve --service --port 0` when it is not
already healthy, then execs the TUI client. Closing the TUI detaches the
client while the service keeps its private ID-mapped mount namespace;
launching OpenCode again in the same directory reconnects to that service
through the workspace `opencode/service.json` and naturally picks up the
current broker metadata. If the session helper or ID-mapped mounts are
unavailable, or the launch directory is not readable by `llm`, the wrapper
falls back to `/home/llm/<launcher-user>` while keeping the workspace state
and data isolation.

Per-launcher shared state lives under
`/home/llm/sessions/shared/<launcher-user>/` (the reserved `shared/`
namespace cannot collide with a 16-hex workspace key). The
`shared-credentials` plugin mirrors OpenCode `/connect` credentials, which
v2 stores in each workspace's SQLite database, through the workspace server's
`/api/credential` routes to
`/home/llm/sessions/shared/<launcher-user>/credentials.json` (mode `0600`,
the same array format as `opencode auth export`/`import`). Other workspaces of
the same launcher user poll and import additions, removals, label/value
updates and the active credential switch within a few seconds, while keeping
their own sessions, permissions, logs and plugin data separate. All launcher
processes run as OS user `llm`, so this partition is by launcher username,
not by OS-level permissions; set `OPENCODE_SHARED_CREDENTIALS_DISABLED=1` to
disable syncing.

Agent instructions are split into a tiny always-loaded pointer
(`~/.config/opencode/docs/AGENT_RULES.md`, referenced from `opencode.json`
`instructions`) and an on-demand docs tree under
`~/.config/opencode/docs/` (`README.md` index, `sudo.md`, `sudo-debug.md`,
`platform.md`, `hosts.md`, `detect-env.sh`). Agents read only the doc matching
the task; sudo/platform details are not kept in every agent prompt.

### Local approval broker (no laggy ssh -X)

The per-session (distant) broker on the server forwards approval requests to a
**local broker on the machine where the human launched `opencode`** whenever
one is reachable. The local broker shows a native dialog on the launcher's own
display, so `ssh -X` is no longer needed for approvals. The dialog is the
repo's own `opencode-gui` Rust helper built with **eframe/egui on wgpu**
(Wayland/X11 + Vulkan/OpenGL; no GTK/Qt runtime dependency). If it is
unavailable it still falls back to `zenity`/`kdialog`/`yad`. Locally, the same
mechanism backs the mirrored `llm` account: the per-session broker finds the
human's local broker socket and shows the graphical approval dialog on the
client desktop; if the daemon is not running, the per-session broker itself
falls back to the launcher's local display. On sway, the broker also asks
`swaymsg` to float, move to the current workspace, and focus the dialog window
so it pops up instead of opening hidden/unfocused.

How the connection works:

- The client `~/.local/bin/opencode-local-broker` listens on the private Unix
  socket `~/.local/state/opencode/local-broker.sock`.
- `~/.local/bin/opencode-local-broker-tunnel` keeps a reverse stream-local SSH
  forward alive:
  `-R /home/<user>/.local/state/opencode/local-broker-remote.sock:/home/<user>/.local/state/opencode/local-broker.sock`.
  SSH creates the server-side socket in the launcher user's private home
  directory (mode 0700), so the `llm` account cannot replace it. Keeping the
  local and remote socket names distinct also avoids self-forwarding conflicts
  when the same account is used on both ends.
- The distant broker connects to that forwarded socket and asks for a decision
  (`approve`, `deny`, `accept10`); it still validates the token, builds and
  executes the command on the server. The local broker never executes anything.
- `~/.local/bin/opencode-local-broker-ensure` starts the broker and tunnel when
  needed and is wired into the server's `~/.ssh/config` `Host` block through
  `PermitLocalCommand yes` / `LocalCommand ...` (and invoked by `install.sh`).
- Sudo's own password/askpass prompt is also forwarded to the local broker:
  `/usr/local/lib/opencode/askpass-client` sends an `askpass` request to the
  local broker, which shows the native `opencode-gui password` dialog (falling
  back to `zenity`, `kdialog`, or `yad`) locally and returns the password only
  to sudo on the server over the same encrypted/private path.
  Cancelling the dialog fails sudo authentication; if sudo authenticates another
  way (for example by fingerprint) the dialog is dismissed automatically when
  sudo no longer needs the password. If the local broker or display is
  unavailable, `askpass.sh` falls back to its server-side GUI/TTY prompt.
- If the local broker is not running, has no local display, or is disabled with
  `OPENCODE_LOCAL_BROKER_DISABLED=1`, the distant broker logs it and falls back
  to its own display/TTY prompt.

Logs: `~/.local/state/opencode/local-broker.log` and
`~/.local/state/opencode/local-broker-tunnel.log` on the client; the distant
broker logs to `/run/opencode/workspaces/*/broker.log` on the server.

The privileged one-time setup (Rust launcher/distant broker/local broker/sudo
shim/askpass helper/native `opencode-gui` dialog, `/run/opencode`,
`/home/llm/sessions`, `%llm ALL=(llm) NOPASSWD: ALL`) lives in `server/`. The machine must already
have the `llm` user and group (the client `./install.sh --local-llm` can
create them):

```sh
./server/install-server.sh
# optional, if /tmp is not tmpfs and zram/swap exist:
./server/install-server.sh --configure-tmp
```

The privileged server setup is deliberately **not** run by `install.sh`. Run it
as your normal user; it builds with cargo in your own cache and calls `sudo`
only for the root-owned install steps. If rustup has no default toolchain it
selects nightly; otherwise it copies your existing default toolchain name to
the `llm` account. See [`server/README.md`](server/README.md).

The client `install.sh` **does** sync the OpenCode config to the on-server
`llm` account (`/home/llm/.config/opencode`) over SSH as soon as the client
user is in group `llm` on the server, preserving `local.key` and
`service.json` and pointing `instructions` at the installed
`docs/AGENT_RULES.md`. It also installs the local approval broker on the
client. The on-server OpenCode config
and the local human OpenCode config therefore come from the same bundle.

## Install

```sh
git clone git@github.com:louwenus/opencode-config.git ~/remote   # or pull
cd ~/remote && ./install.sh
opencode service restart    # or restart the TUI
```

`install.sh` writes its full output to `./log` in the repo checkout (and to
the terminal), backs up the existing `~/.config/opencode` to
`/tmp/opencode/backup-<timestamp>` (or
`${TMPDIR:-/tmp}/opencode-<uid>/backup-<timestamp>` when `/tmp/opencode` is not
writable), installs config/agents/plugins, removes
stale agent files not in the bundle, fetches the bearer key if missing,
installs/starts the local approval broker, adds the `LocalCommand` to the
server `Host` block in `~/.ssh/config`, pre-trusts the server's SSH host key
in `~/.ssh/known_hosts` via `ssh-keyscan` (the tunnel daemon and broker run
`ssh` with `BatchMode=yes` and otherwise abort with `Host key verification
failed`; set `LLM_SSH_HOST_KEY_FINGERPRINT=SHA256:...` to require a pinned
fingerprint), and syncs the same config to the
`llm` account on the server (`server/install-llm-config.sh`). The local broker
binary is built from `server/rust/` with cargo when available, else copied
from `/usr/local/lib/opencode/local-broker` on the server if present.

By default, when run on a client (`ON_SERVER=0`), it also connects to
`$SERVER` as the current user, clones/updates the repo at `~/remote` on the
server (or `$LLM_REMOTE_REPO` if set), syncs the local working tree over
top (so uncommitted changes work too), and runs
`./install.sh --no-local-llm --no-tmp --server "$SERVER"` there for the
current user. That installs the server-side OpenCode config and local broker
helper scripts for that user, and updates the server `llm` config. The
privileged one-time server pieces still require `server/install-server.sh`
once per server as your normal user; the remote run warns if they are missing.
Use `--no-remote-setup` to keep `./install.sh` entirely local for the user
side (apart from the bearer-key fetch).

Optional flags:

```sh
./install.sh --local-llm        # create/configure a local llm account
./install.sh --no-local-broker  # skip local approval broker setup
./install.sh --no-server-config # do not sync config to llm on the server
./install.sh --no-remote-setup  # do not clone repo / run install.sh on server
./install.sh --configure-tmp    # RAM-backed /tmp with disk spill (zram/swap)
./install.sh --server HOST      # GPU box (default deserts.mwaaa.fr)
```

When `/tmp` is not tmpfs, the interactive installer proposes making it
RAM-backed with disk spill, and asks separately whether to set up:

- **zram swap** (compressed RAM, default 4 GiB, zstd, priority 100; override
  with `OPENCODE_ZRAM_SIZE=4G`) via the OpenRC `zram` service or systemd
  `zram-swap.service`;
- **disk swapfile** `/swapfile` (default 4 GiB, priority 10), then prompts for
  the size (e.g. `4G` or `2048M`, empty accepts the default; env default
  `OPENCODE_SWAPFILE_SIZE`), checks free disk space, creates it with
  `fallocate`/`dd`, runs `mkswap`/`swapon --priority 10`, and adds
  `/swapfile none swap defaults,pri=10 0 0` to `/etc/fstab`. On **btrfs** root
  it first creates an empty file, clears any btrfs compression property
  (`btrfs property set /swapfile compression ""`, then `none` as fallback) and
  `chattr -c`, applies `chattr +C` (NOCOW) before allocating, then
  allocates/formats/enables — btrfs refuses swapfiles with COW/compression
  extents and `chattr +C` fails if compression is still enabled. An existing
  inactive `/swapfile` (e.g. from a failed attempt) is offered to be removed
  and recreated.

Both are started immediately and enabled at boot; only after a spill target
exists does it enable the tmp-ram boot service (next boot; `/var/tmp/tmp-shadow`
holds the shadow of the pre-boot on-disk `/tmp`).

### How tmpfs spill works (and what the shadow is)

`/tmp` as tmpfs lives in RAM; its pages are anonymous memory. Under pressure
the kernel swaps them out to swap devices in priority order: first to **zram**
(compressed pages, still in RAM, priority 100), then to the on-disk
**/swapfile** (priority 10). Reads fault the pages back transparently. tmpfs
cannot spill to a directory: `/var/tmp/tmp-shadow` is only a bind mount of the
old on-disk `/tmp` made before tmpfs was mounted, preserving files that existed
before boot; new writes to tmpfs are **not** copied or spilled there. If you
want `/tmp` itself on disk, do not mount tmpfs (a disk directory is not a swap
target for tmpfs).

On a client machine the local setup mirrors the on-server setup by default:
`install.sh` creates/updates the local `llm` user and group, installs its
OpenCode config and key/tunnel settings, copies the real OpenCode binary for
it, installs the local launcher + per-session broker + sudo shim + graphical
prompt tool via `server/install-server.sh`, and starts the local approval
broker. Running `opencode` from a graphical session then launches as `llm`
through the wrapper and shows approvals in the native `opencode-gui` dialog
(falling back to `zenity`/`kdialog`/`yad`), using the local broker/display on
the client. Use `--no-local-llm` to skip this on a client; on the server (`ON_SERVER=1`) the
mirror is skipped automatically because `server/install-server.sh` already
manages the server `llm` account. It prints the cleanup commands
(`userdel -r llm`, `gpasswd -d <you> llm`).

## Toolchains and packages

Install tools from the distro repositories; do not unpack `.deb` or
`.pkg.tar.zst` files by hand when a package exists. Agent `sudo` uses the
broker/shim described above (the launcher approves through the forwarded
dialog); see `client/opencode/docs/sudo.md` for the short agent-facing rules.

- AVR firmware builds (rust-keyboard, and the oracle at
  `~/audits/rust-keyboard/repo`): `avr-gcc`, `avr-binutils` and `avr-libc`
  from the repos (`pacman -S` on Artix/Arch, `gcc-avr avr-libc` on Ubuntu),
  plus the `rust-src` component for the pinned nightly.
- `lufa-rs` bindgen is the only manual step: point clang at avr-libc with
  `BINDGEN_EXTRA_CLANG_ARGS`. Arch: `-I/usr/avr/include`. Ubuntu:
  `-I/usr/lib/avr/include -I/usr/include/<multiarch>` (for example
  `aarch64-linux-gnu` on vm).
- Verified with `cargo check --workspace` on both hosts; a warm build is
  ~10-30 s.

## Manual tunnel (without the plugin)

```sh
./tunnel.sh           # forward 127.0.0.1:8080 + 127.0.0.1:8888 -> deserts loopback
./tunnel.sh check     # is it up? (401 = up, needs key)
./test-tunnel.sh      # full round-trip test with the bearer key
```

## Layout

```
HOSTS.md             # pointer to client/opencode/docs/hosts.md
client/opencode/
  opencode.json      # static unified config (one provider, agents, plugins)
  dcp.jsonc          # dcp plugin settings
  agents/            # precise, orchestrator, qwen, qwen-fast, verifier
                     # (bigpickle and deepseek are defined in opencode.json)
  docs/              # on-demand agent docs: index, sudo, sudo-debug, platform, hosts
  plugins/           # host-setup.ts, llm-tunnel.ts, config-update.ts, notify.ts, rtk.ts
client/bin/          # checked-in local broker helper scripts (ensure/tunnel)
install.sh           # client/local-llm installer (+ backup, key fetch, ./log)
server/
  rust/              # Rust launcher, brokers, native GUI dialog (egui/wgpu), askpass, sudo shim
  files/             # askpass, /run + tmp-ram boot files
  install-lib/       # sourced installer modules (remote, local broker, local llm, tmp)
  install-server.sh  # one-time setup (builds as you, sudo for root steps)
  install-llm-config.sh # install/sync config into the llm account on a host
  sync-local-config.sh  # post-pull config sync (+ llm repo snapshot) used by git hooks
  README.md          # server setup details
tunnel.sh            # manual SSH tunnel helper
test-tunnel.sh       # tunnel round-trip test
secrets/local.key    # bearer key (gitignored)
```