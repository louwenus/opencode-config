// host-setup — hostname-aware bootstrap for the unified OpenCode config.
//
// Loaded automatically by OpenCode from ~/.config/opencode/plugins/.
//
// Architecture (single static config, no runtime rewriting):
//
//   opencode.json defines exactly ONE provider:
//     local -> http://127.0.0.1:8080/v1
//
//   On deserts.mwaaa.fr that port is the on-box llama.cpp router. On every
//   other host the llm-tunnel plugin binds the SAME local port
//   (127.0.0.1:8080 -> deserts.mwaaa.fr:8080 over SSH), so the static config
//   works identically everywhere and agents always reference local/*.
//
//   Why nothing is rewritten at runtime: OpenCode v2.4.x runs plugin
//   transforms BEFORE config-defined providers/agents register (verified
//   empirically — the transform editors see an empty registry), so provider
//   stripping, agent remapping and apiKey injection via transforms cannot
//   affect config entities. Everything hostname-aware is therefore either
//   static (install.sh) or lives in the llm-tunnel plugin, which gates on
//   os.hostname() at runtime.
//
// This plugin's remaining jobs:
//   1. Log the detected mode (local vs remote) for diagnostics.
//   2. Ensure the bearer key exists at ~/.config/opencode/local.key:
//      a. already present            -> use it
//      b. repo copy present          -> copy from <repo>/secrets/local.key
//      c. otherwise                  -> scp from deserts.mwaaa.fr (timeout,
//         errors ignored — a missing key only causes 401s, never a crash).
//      Note: OpenCode's config watcher re-reads opencode.json when the key
//      file appears, so a key fetched here is used within the same run;
//      install.sh still fetches it up front so the first run already works.
//   3. Warn (never crash) when the key is missing.
//
// Everything is best-effort: any failure is logged and OpenCode continues.

import { execFile } from "node:child_process"
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync } from "node:fs"
import { homedir, hostname } from "node:os"
import { dirname, join } from "node:path"

const LOCAL_HOST = "deserts.mwaaa.fr"
const KEY_PATH = join(homedir(), ".config", "opencode", "local.key")
const SCP_SOURCE = "deserts.mwaaa.fr:.config/opencode/local.key"
const SCP_TIMEOUT_MS = 20_000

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

function repoKeyPaths(): string[] {
  const paths: string[] = []
  try {
    const marker = readFileSync(join(homedir(), ".config", "opencode", "repo.path"), "utf8").trim()
    if (marker) paths.push(join(marker, "secrets", "local.key"))
  } catch {}
  paths.push(join(homedir(), "remote", "secrets", "local.key"))
  paths.push("/home/llm/remote/secrets/local.key")
  return paths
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

  for (const repoKeyPath of repoKeyPaths()) {
    if (!existsSync(repoKeyPath)) continue
    try {
      copyFileSync(repoKeyPath, KEY_PATH)
      chmodSync(KEY_PATH, 0o600)
      const copied = readKeyFile(KEY_PATH)
      if (copied) {
        console.log(`[host-setup] bearer key copied from ${repoKeyPath}`)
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
      console.error(
        `[host-setup] hostname=${hostname()} -> ${local ? "local" : "remote"} mode ` +
          `(provider "local" @ 127.0.0.1:8080, ${local ? "direct on-box llama.cpp" : "SSH tunnel via llm-tunnel plugin"})`,
      )

      const key = await ensureKey()
      if (!key) {
        console.error("[host-setup] WARNING: no bearer key available; model requests will fail with 401")
      }
    } catch (err) {
      // Never break OpenCode startup because of bootstrap issues.
      console.error(`[host-setup] failed (continuing anyway): ${String(err)}`)
    }
  },
}

export default HostSetupPlugin