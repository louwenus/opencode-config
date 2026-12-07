# opencode-config — unified, hostname-aware OpenCode config

One bundle that works unchanged on the GPU box (`deserts.mwaaa.fr`) and on
remote client machines. OpenCode picks the right setup at startup from the
hostname — no env vars, no templating, no manual edits.

Remote clients run **the same agents on the same models** as the GPU box;
only the provider URL differs (direct `:8080` on-box vs. `:18080` over an
SSH tunnel to the GPU box).

## How it works

`client/opencode/opencode.json` defines **both** providers, serving the same
models (`qwen4-fast` REAP50 32K, `qwen4-precise` IQ3_XXS 64K):

| provider | baseURL | used on |
|---|---|---|
| `local`  | `http://127.0.0.1:8080/v1` (on-box llama.cpp) | the GPU box itself |
| `remote` | `http://127.0.0.1:18080/v1` (SSH tunnel → deserts`:8080`) | all other machines |

The **host-setup** plugin (auto-loaded from `~/.config/opencode/plugins/`)
compares `os.hostname()` (case-insensitive) with `deserts.mwaaa.fr`:

- **On the GPU box → local mode**: keeps `local`, strips `remote`, default
  model `local/qwen4-precise`, no tunnel started.
- **Anywhere else → remote mode**: keeps `remote`, strips `local`, remaps
  agent model refs (`local/*` → `remote/*`, same model names), default
  `remote/qwen4-precise`.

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
  agents/*.md            agent prompts (precise, orchestrator)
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

- **precise** (default) — the coding agent (Qwen4 IQ3_XXS, 64K). GPU box:
  `local/qwen4-precise`; remote clients: the same agent on
  `remote/qwen4-precise` over the tunnel.
- **bigpickle / orchestrator** — OpenCode cloud models; need OpenCode auth.

Note: the GPU box's llama.cpp router keeps **one** model loaded
(`--models-max 1`); loading another evicts the current one. `qwen4-precise`
is the resident model for interactive sessions.

Caveat: an explicit `-m provider/model` resolves from the raw config even if
a provider was stripped at runtime; rely on the default agent/model (or the
picker) on remote clients.