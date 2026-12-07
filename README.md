# opencode-config — unified, hostname-aware OpenCode config

One bundle that works unchanged on the GPU box (`deserts.mwaaa.fr`) and on
remote client machines. OpenCode picks the right setup at startup from the
hostname — no env vars, no templating, no manual edits.

## How it works

`client/opencode/opencode.json` defines **both** providers:

| provider | baseURL | models |
|---|---|---|
| `local`  | `http://127.0.0.1:8080/v1` (on-box llama.cpp) | `qwen4-fast` (REAP50, 32K), `qwen4-precise` (IQ3_XXS, 64K) |
| `remote` | `http://127.0.0.1:18080/v1` (SSH tunnel → deserts`:8080`) | `gemma-4-12b`, `ornith-1-5-9b` |

The **host-setup** plugin (auto-loaded from `~/.config/opencode/plugins/`)
compares `os.hostname()` (case-insensitive) with `deserts.mwaaa.fr`:

- **On the GPU box → local mode**: keeps `local`, strips `remote`, default
  model `local/qwen4-fast`, no tunnel started.
- **Anywhere else → remote mode**: keeps `remote`, strips `local`, remaps
  agents (`local`→`remote/gemma-4-12b`, `precise`→`remote/ornith-1-5-9b`),
  default `remote/gemma-4-12b`.

The **llm-tunnel** plugin keeps the SSH tunnel alive
(`127.0.0.1:18080` → `deserts.mwaaa.fr:8080`) on remote clients and skips
itself entirely on the GPU box. Env overrides: `LLM_TUNNEL_DISABLED=1`,
`LLM_TUNNEL_HOST`, `LLM_TUNNEL_LOCAL_PORT`, `LLM_TUNNEL_REMOTE_PORT`, …

Everything the plugins do is best-effort: failures are logged and OpenCode
continues (a missing key only causes 401s, never a crash).

## Bearer key

llama.cpp on the GPU box requires a Bearer token. The key lives at
`~/.config/opencode/local.key` (chmod 600) and is fetched by host-setup at
startup when missing, in this order:

1. already present → use it
2. copy from this repo's `secrets/local.key`
3. `scp deserts.mwaaa.fr:~/.config/opencode/local.key`

Secrets are never committed (`.gitignore`: `secrets/`, `*.key`, `*.pem`,
`*.env`).

## Layout

```
client/opencode/
  opencode.json          unified config (both providers, agents, plugins)
  dcp.jsonc              context-pruning plugin config
  agents/*.md            agent prompts (local, precise, orchestrator)
  plugins/host-setup.ts  bootstrap: mode detection, key fetch, provider/model fixups
  plugins/llm-tunnel.ts  SSH tunnel manager (skips on the target host)
  plugins/rtk.ts         tooling plugin
install.sh               install the bundle into ~/.config/opencode
tunnel.sh                manual tunnel (same env overrides as the plugin)
test-tunnel.sh           tunnel health check
secrets/                 gitignored; holds local.key
```

## Install

```sh
./install.sh
```

Backs up the existing `~/.config/opencode` to `/tmp/opencode/backup-<stamp>`,
then copies config, agents and plugins. It never touches `local.key`. Restart
the service afterwards (`opencode service restart`) or start a fresh session.

## Agents

- **local** — fast local-first coding agent. GPU box: `qwen4-fast`;
  remote clients: `remote/gemma-4-12b`.
- **precise** — long/hard sessions, larger context. GPU box:
  `qwen4-precise` (64K); remote clients: `remote/ornith-1-5-9b`.
- **bigpickle / orchestrator** — OpenCode cloud models; need OpenCode auth.

Note: the GPU box's llama.cpp router keeps **one** model loaded
(`--models-max 1`); loading another evicts the current one. Prefer
`qwen4-precise` for interactive sessions so evictions are rare.

Caveat: an explicit `-m provider/model` resolves from the raw config even if
a provider was stripped at runtime; rely on the default agent/model (or the
picker) on remote clients.