// llm-tunnel — thin OpenCode client for the shared per-user tunnel daemon.
//
// Loaded automatically by OpenCode from ~/.config/opencode/plugins/.
// This plugin no longer supervises ssh directly. It registers the current
// OpenCode server PID in ~/.local/state/opencode/llm-tunnel-clients/ and
// ensures the background `opencode-tunnel-daemon` is running. One daemon
// supervises the llama.cpp and SearXNG forwards for all OpenCode servers of
// the user, and exits when no registered OpenCode process remains alive.
//
// Daemon configuration (~/.config/opencode/llm-tunnel.json) and environment
// overrides (LLM_TUNNEL_*) are unchanged; see server/rust/src/bin/tunnel_daemon.rs:
//   local  127.0.0.1:8080 -> remote 127.0.0.1:8080  llama.cpp (provider)
//   local  127.0.0.1:8888 -> remote 127.0.0.1:8888  SearXNG   (web search)
// Optional override: OPENCODE_TUNNEL_DAEMON=/path/to/opencode-tunnel-daemon

import { spawn } from "node:child_process"
import { accessSync, appendFileSync, constants, mkdirSync, rmSync, statSync, writeFileSync } from "node:fs"
import { homedir } from "node:os"
import { dirname, join } from "node:path"

function stateDir(): string {
  // Keep tunnel registration global per user even when OpenCode runs with a
  // per-workspace XDG_STATE_HOME.
  return process.env.OPENCODE_TUNNEL_STATE_DIR || join(homedir(), ".local", "state", "opencode")
}

function log(message: string): void {
  try {
    const file = join(stateDir(), "llm-tunnel.log")
    mkdirSync(dirname(file), { recursive: true })
    appendFileSync(file, `${new Date().toISOString()} [llm-tunnel plugin] ${message}\n`)
  } catch {
    // logging must never break the plugin
  }
}

function findDaemon(): string | null {
  const candidates: Array<string | undefined> = [
    process.env.OPENCODE_TUNNEL_DAEMON,
    join(homedir(), ".local", "bin", "opencode-tunnel-daemon"),
    "/usr/local/lib/opencode/tunnel-daemon",
  ]
  for (const dir of (process.env.PATH || "").split(":")) {
    if (dir) candidates.push(join(dir, "opencode-tunnel-daemon"))
  }
  for (const candidate of candidates) {
    if (!candidate) continue
    try {
      accessSync(candidate, constants.X_OK)
      if (statSync(candidate).isFile()) return candidate
    } catch {
      // try the next candidate
    }
  }
  return null
}

export const LlmTunnelPlugin = {
  id: "llm-tunnel",
  async setup(_ctx: any) {
    const state = stateDir()
    const clientsDir = join(state, "llm-tunnel-clients")
    mkdirSync(clientsDir, { recursive: true, mode: 0o700 })
    const name = `client-${process.pid}-${Date.now()}-${Math.random().toString(36).slice(2)}`
    const clientFile = join(clientsDir, name)
    writeFileSync(clientFile, `${process.pid}\n`, { mode: 0o600 })

    let cleaned = false
    const cleanup = async () => {
      if (cleaned) return
      cleaned = true
      try {
        rmSync(clientFile, { force: true })
      } catch {
        // ignore cleanup errors; the daemon will also reap dead PIDs
      }
    }

    const daemon = findDaemon()
    if (!daemon) {
      log("opencode-tunnel-daemon not found; tunnel unavailable")
      return cleanup
    }
    try {
      const child = spawn(daemon, [], {
        detached: true,
        stdio: "ignore",
        env: process.env,
        cwd: homedir(),
      })
      child.on("error", (err) => {
        log(`failed to spawn ${daemon}: ${String(err)}`)
      })
      child.unref()
    } catch (err) {
      log(`failed to spawn ${daemon}: ${String(err)}`)
      await cleanup()
    }
    return cleanup
  },
}

export default LlmTunnelPlugin
