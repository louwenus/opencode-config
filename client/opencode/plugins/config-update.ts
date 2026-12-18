// config-update — sync installed OpenCode config from the repo bundle and warn
// when the repo has newer upstream commits waiting.
//
// Loaded automatically by OpenCode from ~/.config/opencode/plugins/.
//
// What it does (best-effort, never crashes startup):
//   1. Finds the config repo bundle (client/opencode) from:
//        - OPENCODE_CONFIG_REPO / config-update.json "repo"
//        - ~/.config/opencode/repo.path (written by install.sh)
//        - ~/remote, ~/opencode-config, /home/llm/remote, or an ancestor of cwd
//   2. If autoApply is on, copies any bundle file whose repo mtime is newer than
//      the installed file (new files are always copied). This means after a
//      `git pull` in the repo, the next OpenCode start refreshes ~/.config/opencode
//      without rerunning install.sh. Per-host files (local.key, service.json,
//      local-broker.conf, llm-tunnel.json, repo.path, non-managed instructions
//      in opencode.json) are preserved.
//      Older repo files never overwrite newer installed files, so a stale
//      server checkout cannot downgrade a freshly synced config.
//   3. If autoFetch is on (throttled by fetchIntervalHours), runs `git fetch`
//      asynchronously and warns (log + desktop notification) when the current
//      branch is behind its upstream. The repo is NOT auto-pulled/merged.
//
// Optional config: ~/.config/opencode/config-update.json
//   {
//     "enabled": true,
//     "autoApply": true,
//     "autoFetch": true,
//     "fetchIntervalHours": 6,
//     "notify": true,
//     "repo": "/path/to/opencode-config"
//   }
//
// Environment overrides:
//   OPENCODE_CONFIG_UPDATE_DISABLED=1
//   OPENCODE_CONFIG_AUTO_UPDATE=0
//   OPENCODE_CONFIG_AUTO_FETCH=0
//   OPENCODE_CONFIG_REPO=/path/to/repo
//   OPENCODE_CONFIG_FETCH_INTERVAL_HOURS=6
//   OC_NO_NOTIFY=1

import { execFile } from "node:child_process"
import {
  chmodSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  statSync,
  utimesSync,
  writeFileSync,
} from "node:fs"
import { homedir } from "node:os"
import { dirname, join, relative, resolve, sep } from "node:path"

type UpdateConfig = {
  enabled: boolean
  autoApply: boolean
  autoFetch: boolean
  fetchIntervalHours: number
  notify: boolean
  repo?: string
}

const INSTALL_DIR = join(homedir(), ".config", "opencode")
const CONFIG_FILE = join(INSTALL_DIR, "config-update.json")
const REPO_PATH_FILE = join(INSTALL_DIR, "repo.path")
const STATE_DIR = join(process.env.XDG_STATE_HOME || join(homedir(), ".local", "state"), "opencode")
const FETCH_STATE_FILE = join(STATE_DIR, "config-update-fetch.json")

const DEFAULTS: UpdateConfig = {
  enabled: true,
  autoApply: true,
  autoFetch: true,
  fetchIntervalHours: 6,
  notify: true,
}

function log(message: string): void {
  console.error(`[config-update] ${message}`)
}

function loadConfig(): UpdateConfig {
  const cfg: UpdateConfig = { ...DEFAULTS }
  try {
    if (existsSync(CONFIG_FILE)) {
      const raw = JSON.parse(readFileSync(CONFIG_FILE, "utf8")) as Partial<UpdateConfig>
      for (const key of Object.keys(DEFAULTS) as (keyof UpdateConfig)[]) {
        if (raw[key] !== undefined) (cfg as any)[key] = raw[key]
      }
      if (raw.repo !== undefined) cfg.repo = raw.repo
    }
  } catch (err) {
    log(`config error in ${CONFIG_FILE}: ${String(err)}`)
  }
  const env = process.env
  if (env.OPENCODE_CONFIG_UPDATE_DISABLED === "1" || env.OPENCODE_CONFIG_UPDATE_DISABLED === "true") cfg.enabled = false
  if (env.OPENCODE_CONFIG_AUTO_UPDATE === "0" || env.OPENCODE_CONFIG_AUTO_UPDATE === "false") cfg.autoApply = false
  if (env.OPENCODE_CONFIG_AUTO_FETCH === "0" || env.OPENCODE_CONFIG_AUTO_FETCH === "false") cfg.autoFetch = false
  if (env.OPENCODE_CONFIG_REPO) cfg.repo = env.OPENCODE_CONFIG_REPO
  if (env.OPENCODE_CONFIG_FETCH_INTERVAL_HOURS !== undefined) {
    const value = Number(env.OPENCODE_CONFIG_FETCH_INTERVAL_HOURS)
    if (Number.isFinite(value) && value >= 0) cfg.fetchIntervalHours = value
  }
  return cfg
}

function expandHome(path: string): string {
  if (path === "~") return homedir()
  if (path.startsWith("~/")) return join(homedir(), path.slice(2))
  return path
}

function isBundle(repoRoot: string): boolean {
  return existsSync(join(repoRoot, "client", "opencode", "opencode.json"))
}

function findRepo(cfg: UpdateConfig): string | null {
  const candidates: string[] = []
  if (cfg.repo) candidates.push(cfg.repo)
  if (process.env.OPENCODE_CONFIG_REPO) candidates.push(process.env.OPENCODE_CONFIG_REPO)
  try {
    const marker = readFileSync(REPO_PATH_FILE, "utf8").trim()
    if (marker) candidates.push(marker)
  } catch {}
  candidates.push(
    join(homedir(), "remote"),
    join(homedir(), "opencode-config"),
    "/home/llm/remote",
  )
  let cwd = resolve(process.cwd())
  for (let i = 0; i < 4; i++) {
    candidates.push(cwd)
    const parent = dirname(cwd)
    if (parent === cwd) break
    cwd = parent
  }
  for (const candidate of candidates) {
    if (!candidate) continue
    try {
      const root = resolve(expandHome(candidate))
      if (isBundle(root)) return root
    } catch {}
  }
  return null
}

function listFiles(root: string, dir = root, out: string[] = []): string[] {
  let entries: ReturnType<typeof readdirSync> = []
  try {
    entries = readdirSync(dir, { withFileTypes: true })
  } catch {
    return out
  }
  for (const entry of entries as any[]) {
    const full = join(dir, entry.name)
    if (entry.isDirectory()) {
      listFiles(root, full, out)
    } else if (entry.isFile()) {
      out.push(relative(root, full))
    }
  }
  return out
}

function shouldSkip(rel: string): boolean {
  const normalized = rel.split(sep).join("/")
  if (normalized === "local.key" || normalized === "repo.path") return true
  if (normalized.endsWith(".key") || normalized.startsWith("secrets/")) return true
  if (normalized.includes(".tmp-")) return true
  return false
}

function desiredContent(rel: string, srcPath: string, dstPath: string): Buffer {
  const raw = readFileSync(srcPath)
  if (rel.split(sep).join("/") !== "opencode.json") return raw
  try {
    const incoming = JSON.parse(raw.toString("utf8"))
    const existing = existsSync(dstPath) ? JSON.parse(readFileSync(dstPath, "utf8")) : {}
    const merged: string[] = []
    for (const source of [incoming.instructions, existing.instructions]) {
      if (!Array.isArray(source)) continue
      for (const path of source) {
        if (typeof path !== "string") continue
        if (path === "launcher.md" || path.endsWith("/launcher.md")) continue
        if (!merged.includes(path)) merged.push(path)
      }
    }
    const desiredDoc = join(INSTALL_DIR, "docs", "AGENT_RULES.md")
    if (!merged.includes(desiredDoc)) merged.push(desiredDoc)
    incoming.instructions = merged
    return Buffer.from(`${JSON.stringify(incoming, null, 2)}\n`)
  } catch {
    return raw
  }
}

function notify(cfg: UpdateConfig, title: string, body: string): void {
  if (!cfg.notify || process.env.OC_NO_NOTIFY === "1") return
  try {
    execFile(
      "notify-send",
      ["-a", "OpenCode", "-i", "software-update", title, body],
      { timeout: 5_000 },
      () => {},
    )
  } catch {}
}

function applyBundle(repoRoot: string, cfg: UpdateConfig): string[] {
  const bundle = join(repoRoot, "client", "opencode")
  const changed: string[] = []
  for (const rel of listFiles(bundle)) {
    if (shouldSkip(rel)) continue
    const src = join(bundle, rel)
    const dst = join(INSTALL_DIR, rel)
    let srcStat
    try {
      srcStat = statSync(src)
      if (!srcStat.isFile()) continue
    } catch {
      continue
    }
    if (existsSync(dst)) {
      try {
        const dstStat = statSync(dst)
        // Never overwrite a newer installed file from an older/stale checkout.
        if (srcStat.mtimeMs <= dstStat.mtimeMs) continue
      } catch {}
    }
    let desired: Buffer
    try {
      desired = desiredContent(rel, src, dst)
    } catch (err) {
      log(`cannot read ${src}: ${String(err)}`)
      continue
    }
    let same = false
    try {
      if (existsSync(dst)) same = readFileSync(dst).equals(desired)
    } catch {}
    if (!same) {
      try {
        mkdirSync(dirname(dst), { recursive: true })
        const tmp = `${dst}.tmp-${process.pid}`
        writeFileSync(tmp, desired)
        chmodSync(tmp, 0o644)
        renameSync(tmp, dst)
        changed.push(rel.split(sep).join("/"))
      } catch (err) {
        log(`cannot update ${dst}: ${String(err)}`)
        continue
      }
    }
    try {
      utimesSync(dst, srcStat.atime, srcStat.mtime)
    } catch {}
  }
  if (changed.length > 0) {
    const summary = changed.slice(0, 6).join(", ") + (changed.length > 6 ? `, +${changed.length - 6} more` : "")
    log(`auto-updated ${changed.length} config file(s) from ${bundle}: ${summary}`)
    notify(cfg, "OpenCode config updated", `Synced ${changed.length} file(s) from ${repoRoot}; restart OpenCode if plugin code changed.`)
  }
  return changed
}

function runGit(repoRoot: string, args: string[], timeoutMs: number): Promise<{ ok: boolean; stdout: string; stderr: string }> {
  return new Promise((resolvePromise) => {
    const env: NodeJS.ProcessEnv = { ...process.env, GIT_TERMINAL_PROMPT: "0" }
    if (!env.GIT_SSH_COMMAND) env.GIT_SSH_COMMAND = "ssh -o BatchMode=yes -o ConnectTimeout=10"
    try {
      execFile(
        "git",
        ["-C", repoRoot, ...args],
        { timeout: timeoutMs, maxBuffer: 1024 * 1024, env },
        (err, stdout, stderr) => {
          resolvePromise({
            ok: !err,
            stdout: String(stdout || "").trim(),
            stderr: String(stderr || "").trim(),
          })
        },
      )
    } catch (err) {
      resolvePromise({ ok: false, stdout: "", stderr: String(err) })
    }
  })
}

async function maybeFetch(repoRoot: string, cfg: UpdateConfig): Promise<boolean> {
  if (!cfg.autoFetch) return false
  const intervalMs = Math.max(0, Number(cfg.fetchIntervalHours) || 0) * 3600_000
  try {
    if (existsSync(FETCH_STATE_FILE)) {
      const state = JSON.parse(readFileSync(FETCH_STATE_FILE, "utf8"))
      if (state.repo === repoRoot && Date.now() - Number(state.attemptedAt || 0) < intervalMs) return false
    }
  } catch {}
  const res = await runGit(repoRoot, ["fetch", "--quiet", "--prune", "--no-tags"], 15_000)
  try {
    mkdirSync(STATE_DIR, { recursive: true })
    writeFileSync(
      FETCH_STATE_FILE,
      `${JSON.stringify({ repo: repoRoot, attemptedAt: Date.now(), ok: res.ok })}\n`,
    )
  } catch {}
  if (!res.ok) log(`git fetch failed (non-fatal): ${res.stderr.slice(0, 200)}`)
  return res.ok
}

async function upstreamStatus(repoRoot: string): Promise<{ upstream: string | null; behind: number }> {
  const up = await runGit(repoRoot, ["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"], 4_000)
  if (!up.ok || !up.stdout) return { upstream: null, behind: 0 }
  const count = await runGit(repoRoot, ["rev-list", "--count", "HEAD..@{u}"], 4_000)
  const behind = Number.parseInt(count.stdout || "0", 10)
  return { upstream: up.stdout, behind: Number.isFinite(behind) ? behind : 0 }
}

async function checkUpstream(repoRoot: string, cfg: UpdateConfig): Promise<void> {
  if (!existsSync(join(repoRoot, ".git"))) return
  if (cfg.autoFetch) await maybeFetch(repoRoot, cfg)
  const { upstream, behind } = await upstreamStatus(repoRoot)
  if (!upstream) return
  if (behind > 0) {
    const message =
      `config repo ${repoRoot} is ${behind} commit(s) behind ${upstream}; ` +
      `run 'git -C ${repoRoot} pull --ff-only' (local config will auto-sync on next OpenCode start; ` +
      `./install.sh also updates server/broker pieces)`
    log(`WARNING: ${message}`)
    notify(cfg, "OpenCode config update available", message)
  }
}

export const ConfigUpdatePlugin = {
  id: "config-update",
  async setup(_ctx: any) {
    const cfg = loadConfig()
    if (!cfg.enabled) {
      log("disabled")
      return
    }
    try {
      const repo = findRepo(cfg)
      if (!repo) {
        log("no config repo found (set OPENCODE_CONFIG_REPO or clone to ~/remote)")
        return
      }
      if (cfg.autoApply) {
        try {
          applyBundle(repo, cfg)
        } catch (err) {
          log(`auto-apply failed (continuing): ${String(err)}`)
        }
      }
      void checkUpstream(repo, cfg).catch((err) => log(`upstream check failed (continuing): ${String(err)}`))
    } catch (err) {
      log(`failed (continuing anyway): ${String(err)}`)
    }
  },
}

export default ConfigUpdatePlugin
