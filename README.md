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
| any other machine | SSH tunnel (llm-tunnel plugin) → deserts `127.0.0.1:8080` | SSH tunnel (llm-tunnel plugin) → deserts `127.0.0.1:8888` |

## How it works

`client/opencode/opencode.json` is static and hostname-independent: one
provider (`local`, models `qwen4-fast` REAP50 32K and `qwen4-precise`
IQ3_XXS 64K — the llama.cpp slot is 65536 tokens and `parallel = 2`),
agents `precise` (default), `bigpickle`, `orchestrator`, the local workers
`qwen` and `qwen-fast`, and the read-only `verifier`. The router keeps one
model resident (`--models-max 1`): requesting the other one evicts it and
pays a full reload (roughly 1-3 minutes on a cold page cache).

The **llm-tunnel** plugin (auto-loaded from `~/.config/opencode/plugins/`)
compares `os.hostname()` (case-insensitive) with `deserts.mwaaa.fr` and keeps
two SSH forwards alive on every other machine — `127.0.0.1:8080` for
llama.cpp and `127.0.0.1:8888` for SearXNG — each supervised independently,
so a failure on one port never takes the other down; on the GPU box it skips
itself entirely. Env overrides: `LLM_TUNNEL_DISABLED=1`, `LLM_TUNNEL_HOST`,
`LLM_TUNNEL_LOCAL_PORT`, `LLM_TUNNEL_REMOTE_PORT`,
`LLM_TUNNEL_SEARCH_LOCAL_PORT`, `LLM_TUNNEL_SEARCH_REMOTE_PORT`, …

### Web search

`opencode.json` sets `websearch.provider: "searxng"` and points the
`opencode-plugin-searxng` plugin at `http://127.0.0.1:8888/search` (the
plugin appends `/search`, giving `/search/search` — the endpoint SearXNG
serves under its `/search` root). On the GPU box that URL is answered
directly; on remote clients the llm-tunnel plugin's `8888` forward makes
SearXNG see the request as coming from `127.0.0.1`, which is on its
limiter's `pass_ip` whitelist — tunneled clients get unlimited,
un-throttled searches with no API key (the plugin cannot send one anyway).

Note: if a server is saved via Settings → Web search on a client, that
saved connection takes precedence over the bundle's `options.url`.

The **host-setup** plugin only logs the detected mode and makes sure the
bearer key exists (see below). It deliberately does NOT rewrite providers,
agents or models at runtime: OpenCode v2.4.x runs plugin transforms before
config-defined entities register, so such edits cannot take effect.

Everything is best-effort: failures are logged and OpenCode continues (a
missing key only causes 401s, never a crash).

## Bearer key

llama.cpp on the GPU box requires a Bearer token. The key lives at
`~/.config/opencode/local.key` (chmod 600) and is read by the config via
`{file:...}` at parse time.

1. `install.sh` fetches it when missing, in this order:
   a. already present → use it
   b. copy from this repo's `secrets/local.key`
   c. `scp deserts.mwaaa.fr:.config/opencode/local.key`
2. The host-setup plugin repeats the same steps at startup as a safety net.
   If it fetches the key mid-run, OpenCode's config watcher re-reads
   `opencode.json` the moment the key file appears, `{file:...}` resolves,
   and the key is sent within the SAME run — no restart needed
   (verified on v2.4.5, probe run #4: missing key at startup → plugin
   copies it → watcher re-parse → authenticated request → exit 0).

`secrets/` is gitignored, so fresh clones rely on the scp fallback (requires
SSH access to deserts).

## Install

```sh
git clone git@github.com:louwenus/opencode-config.git ~/llm/remote   # or pull
cd ~/llm/remote && ./install.sh
opencode service restart    # or restart the TUI
```

`install.sh` backs up the existing `~/.config/opencode` to
`/tmp/opencode/backup-<timestamp>`, installs config/agents/plugins, removes
stale agent files not in the bundle, and fetches the bearer key if missing.

## Toolchains and packages

Install tools from the distro repositories; do not unpack `.deb` or
`.pkg.tar.zst` files by hand when a package exists. `sudo` is plain
interactive sudo (the user confirms through the forwarded agent).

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
HOSTS.md             # machine topology + reachability rules
client/opencode/
  opencode.json      # static unified config (one provider, agents, plugins)
  dcp.jsonc          # dcp plugin settings
  agents/            # precise, orchestrator, qwen, qwen-fast, verifier
                     # (bigpickle is defined in opencode.json)
  plugins/           # host-setup.ts, llm-tunnel.ts, rtk.ts (auto-loaded)
install.sh           # install into ~/.config/opencode (+ backup, key fetch)
tunnel.sh            # manual SSH tunnel helper
test-tunnel.sh       # tunnel round-trip test
secrets/local.key    # bearer key (gitignored)
```