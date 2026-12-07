// host-setup — hostname-aware bootstrap for the unified OpenCode config.
//
// Loaded automatically by OpenCode from ~/.config/opencode/plugins/.
//
// One static config (client/opencode/opencode.json) defines BOTH providers:
//   local  -> http://127.0.0.1:8080/v1   (on-box llama.cpp, deserts.mwaaa.fr)
//   remote -> http://127.0.0.1:18080/v1  (SSH tunnel to deserts, other hosts)
//
// This plugin decides which one applies, using os.hostname() (case-insensitive):
//   hostname == deserts.mwaaa.fr  -> local mode  (direct 8080, no tunnel)
//   otherwise                     -> remote mode (tunnel on 18080, kept alive
//                                                    by the llm-tunnel plugin)
//
// What it does at startup, in order:
//   1. Ensures the bearer key exists at ~/.config/opencode/local.key:
//      a. already present            -> use it
//      b. repo copy present          -> copy from ~/llm/remote/secrets/local.key
//      c. otherwise                  -> scp from deserts.mwaaa.fr (timeout,
//         errors ignored — a missing key only causes 401s, never a crash)
//   2. Removes the provider that does not apply to this host, so stale
//      models never show up in model pickers.
//   3. Sets settings.apiKey at runtime (config {file:} substitution happens
//      at parse time, before plugins load, so a key fetched in step 1 would
//      not be picked up otherwise).
//   4. Sets the default model for the mode.
//   5. On remote hosts, remaps agent model refs (local/* -> remote/*) so the
//      inline agents keep working after the local provider is removed.
//
// Everything is best-effort: any failure is logged and OpenCode continues.

import { execFile } from "node:child_process"
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync } from "node:fs"
import { homedir, hostname } from "node:os"
import { dirname, join } from "node:path"

const LOCAL_HOST = "deserts.mwaaa.fr"
const KEY_PATH = join(homedir(), ".config", "opencode", "local.key")
const REPO_KEY_PATH = join(homedir(), "llm", "remote", "secrets", "local.key")
const SCP_SOURCE = "deserts.mwaaa.fr:.config/opencode/local.key"
const SCP_TIMEOUT_MS = 20_000

// Fallback agent remap for remote hosts (the local provider is gone): same
// model names, only the provider changes — the tunnel reaches the same
// llama.cpp server. Used only if editor.list() is unavailable.
const REMOTE_AGENT_MODELS: Record<string, string> = {
  precise: "remote/qwen4-precise",
}

export function isLocalHost(name: string = hostname()): boolean {
  return name.trim().toLowerCase() === LOCAL_HOST
}

function readKeyFile(path: string): string | null {
  try {
    const value = readFileSync(path, "utf8").trim()
    return value || null
  } catch {
    return null
  }
}

async function scpKey(): Promise<boolean> {
  return new Promise((resolve) => {
    execFile(
      "scp",
      ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "StrictHostKeyChecking=accept-new", SCP_SOURCE, KEY_PATH],
      { timeout: SCP_TIMEOUT_MS },
      (err) => resolve(!err),
    )
  })
}

// Returns the bearer key, or null if it could not be obtained.
async function ensureKey(): Promise<string | null> {
  const existing = readKeyFile(KEY_PATH)
  if (existing) return existing

  try {
    mkdirSync(dirname(KEY_PATH), { recursive: true })
  } catch (err) {
    console.error(`[host-setup] cannot create ${dirname(KEY_PATH)}: ${String(err)}`)
    return null
  }

  if (existsSync(REPO_KEY_PATH)) {
    try {
      copyFileSync(REPO_KEY_PATH, KEY_PATH)
      chmodSync(KEY_PATH, 0o600)
      const copied = readKeyFile(KEY_PATH)
      if (copied) {
        console.log(`[host-setup] bearer key copied from ${REPO_KEY_PATH}`)
        return copied
      }
    } catch (err) {
      console.error(`[host-setup] repo key copy failed: ${String(err)}`)
    }
  }

  try {
    const ok = await scpKey()
    if (ok) {
      try {
        chmodSync(KEY_PATH, 0o600)
      } catch {}
      const fetched = readKeyFile(KEY_PATH)
      if (fetched) {
        console.log(`[host-setup] bearer key fetched from ${SCP_SOURCE}`)
        return fetched
      }
    } else {
      console.error(`[host-setup] scp of ${SCP_SOURCE} failed; continuing without a bearer key`)
    }
  } catch (err) {
    console.error(`[host-setup] scp failed: ${String(err)}`)
  }
  return null
}

export const HostSetupPlugin = {
  id: "host-setup",
  async setup(ctx: any) {
    try {
      const local = isLocalHost()
      const activeProvider = local ? "local" : "remote"
      const inactiveProvider = local ? "remote" : "local"
      console.error(`[host-setup] hostname=${hostname()} -> ${local ? "local" : "remote"} mode (provider "${activeProvider}")`)

      const key = await ensureKey()
      if (!key) {
        console.error("[host-setup] WARNING: no bearer key available; provider requests will fail with 401")
      }

      if (ctx.provider?.transform) {
        await ctx.provider.transform((editor: any) => {
          // Note: editor.remove() does not detach config-defined providers,
          // so strip the inactive provider's models instead — model selection
          // resolves through the (transformed) registry.
          try {
            const record = editor.get(inactiveProvider)
            const models = record?.models
            if (models) {
              for (const modelID of models.keys()) {
                try {
                  editor.models.remove(inactiveProvider, modelID)
                } catch (err) {
                  console.error(`[host-setup] could not remove model ${inactiveProvider}/${modelID}: ${String(err)}`)
                }
              }
            }
          } catch (err) {
            console.error(`[host-setup] could not strip models of "${inactiveProvider}": ${String(err)}`)
          }
          try {
            editor.remove(inactiveProvider)
          } catch (err) {
            console.error(`[host-setup] could not remove provider "${inactiveProvider}": ${String(err)}`)
          }
          if (key) {
            try {
              editor.update(activeProvider, (provider: any) => {
                provider.settings = { ...(provider.settings ?? {}), apiKey: key }
              })
            } catch (err) {
              console.error(`[host-setup] could not set apiKey on "${activeProvider}": ${String(err)}`)
            }
          }
        })
      }

      if (ctx.model?.transform) {
        await ctx.model.transform((editor: any) => {
          try {
            // Same model on both ends of the tunnel; only the provider differs.
            editor.default.set(activeProvider, "qwen4-precise")
          } catch (err) {
            console.error(`[host-setup] could not set default model: ${String(err)}`)
          }
        })
      }

      if (!local && ctx.agent?.transform) {
        await ctx.agent.transform((editor: any) => {
          // The tunnel reaches the same server, so agents keep their model
          // name — only the provider prefix changes (local/ -> remote/).
          let ids: string[] = Object.keys(REMOTE_AGENT_MODELS)
          try {
            const listed = typeof editor.list === "function" ? editor.list() : null
            if (listed instanceof Map) ids = [...listed.keys()]
          } catch {}
          for (const id of ids) {
            try {
              editor.update(id, (agent: any) => {
                const model = agent?.model
                if (typeof model === "string" && model.startsWith("local/")) {
                  agent.model = `remote/${model.slice("local/".length)}`
                }
              })
            } catch (err) {
              console.error(`[host-setup] could not remap agent "${id}" model: ${String(err)}`)
            }
          }
        })
      }
    } catch (err) {
      // Never break OpenCode startup because of bootstrap issues.
      console.error(`[host-setup] failed (continuing anyway): ${String(err)}`)
    }
  },
}

export default HostSetupPlugin