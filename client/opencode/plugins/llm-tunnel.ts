// llm-tunnel — keep an SSH tunnel to the llama.cpp server alive.
//
// Loaded automatically by OpenCode from ~/.config/opencode/plugins/.
// On service start it opens a local forward and then health-checks it. If the
// ssh process dies, or the forwarded HTTP endpoint stops answering, it kills
// the stale session and reconnects with capped exponential backoff.
//
// Defaults match remote/README.md:
//   local  127.0.0.1:8080  ->  remote 127.0.0.1:8080  via deserts.mwaaa.fr
//   (the local port matches opencode.json's provider port — the static config
//   only ever talks to 127.0.0.1:8080, direct on deserts, tunneled elsewhere)
//
// Optional config: ~/.config/opencode/llm-tunnel.json
//   {
//     "enabled": true,
//     "host": "deserts.mwaaa.fr",
//     "user": "mwa",
//     "localPort": 8080,
//     "remoteHost": "127.0.0.1",
//     "remotePort": 8080,
//     "intervalMs": 10000,
//     "connectTimeoutSec": 10,
//     "serverAliveIntervalSec": 5,
//     "serverAliveCountMax": 2,
//     "startupTimeoutMs": 10000,
//     "requiredAgentKeyFingerprint": "SHA256:..."
//   }
//
// Environment overrides (useful for testing):
//   LLM_TUNNEL_DISABLED=1
//   LLM_TUNNEL_HOST, LLM_TUNNEL_USER
//   LLM_TUNNEL_LOCAL_PORT, LLM_TUNNEL_REMOTE_HOST, LLM_TUNNEL_REMOTE_PORT
//   LLM_TUNNEL_INTERVAL_MS, LLM_TUNNEL_LOG
//   LLM_TUNNEL_CONNECT_TIMEOUT_SEC, LLM_TUNNEL_SERVER_ALIVE_INTERVAL_SEC
//   LLM_TUNNEL_SERVER_ALIVE_COUNT_MAX, LLM_TUNNEL_STARTUP_TIMEOUT_MS
//   LLM_TUNNEL_REQUIRED_AGENT_KEY_FINGERPRINT

import { spawn, type ChildProcess } from "node:child_process"
import { appendFileSync, existsSync, mkdirSync, readFileSync } from "node:fs"
import { request } from "node:http"
import { homedir, hostname } from "node:os"
import { dirname, join } from "node:path"

type TunnelConfig = {
  enabled: boolean
  host: string
  user?: string
  localPort: number
  remoteHost: string
  remotePort: number
  intervalMs: number
  connectTimeoutSec: number
  serverAliveIntervalSec: number
  serverAliveCountMax: number
  startupTimeoutMs: number
  // If set, only attempt ssh when this key fingerprint is present in ssh-agent.
  // Prevents auth-failure loops when the agent/key isn't loaded yet.
  requiredAgentKeyFingerprint?: string
  logFile: string
}

const DEFAULTS: TunnelConfig = {
  enabled: true,
  host: "deserts.mwaaa.fr",
  // Must match the provider port in opencode.json (8080).
  localPort: 8080,
  remoteHost: "127.0.0.1",
  remotePort: 8080,
  intervalMs: 10_000,
  connectTimeoutSec: 10,
  // Detect dead network quickly: 5s * 2 = ~10s after link loss.
  serverAliveIntervalSec: 5,
  serverAliveCountMax: 2,
  // Kill ssh if it hasn't produced a healthy tunnel within this time.
  // This covers hangs that ConnectTimeout/ServerAlive don't catch.
  startupTimeoutMs: 10_000,
  // Default: MLDSA key used for deserts.mwaaa.fr (from ~/id_mldsa44_ed25519.pub).
  requiredAgentKeyFingerprint: "SHA256:9aUpCfcpbQap4JnigGEgw6WjwmY8c5CUKoRRdlz4CAg",
  logFile: join(process.env.XDG_STATE_HOME || join(homedir(), ".local", "state"), "opencode", "llm-tunnel.log"),
}

function loadConfig(): TunnelConfig {
  const cfg: TunnelConfig = { ...DEFAULTS }
  const file = join(homedir(), ".config", "opencode", "llm-tunnel.json")
  try {
    if (existsSync(file)) {
      const raw = JSON.parse(readFileSync(file, "utf8")) as Partial<TunnelConfig>
      for (const key of Object.keys(DEFAULTS) as (keyof TunnelConfig)[]) {
        if (raw[key] !== undefined) (cfg as any)[key] = raw[key]
      }
    }
  } catch (err) {
    cfg.enabled = false
    log(cfg, `config error in ${file}: ${String(err)}`)
  }

  const env = process.env
  if (env.LLM_TUNNEL_DISABLED === "1" || env.LLM_TUNNEL_DISABLED === "true") cfg.enabled = false
  if (env.LLM_TUNNEL_HOST) cfg.host = env.LLM_TUNNEL_HOST
  if (env.LLM_TUNNEL_USER) cfg.user = env.LLM_TUNNEL_USER
  if (env.LLM_TUNNEL_LOCAL_PORT) cfg.localPort = Number(env.LLM_TUNNEL_LOCAL_PORT)
  if (env.LLM_TUNNEL_REMOTE_HOST) cfg.remoteHost = env.LLM_TUNNEL_REMOTE_HOST
  if (env.LLM_TUNNEL_REMOTE_PORT) cfg.remotePort = Number(env.LLM_TUNNEL_REMOTE_PORT)
  if (env.LLM_TUNNEL_INTERVAL_MS) cfg.intervalMs = Number(env.LLM_TUNNEL_INTERVAL_MS)
  if (env.LLM_TUNNEL_CONNECT_TIMEOUT_SEC) cfg.connectTimeoutSec = Number(env.LLM_TUNNEL_CONNECT_TIMEOUT_SEC)
  if (env.LLM_TUNNEL_SERVER_ALIVE_INTERVAL_SEC) cfg.serverAliveIntervalSec = Number(env.LLM_TUNNEL_SERVER_ALIVE_INTERVAL_SEC)
  if (env.LLM_TUNNEL_SERVER_ALIVE_COUNT_MAX) cfg.serverAliveCountMax = Number(env.LLM_TUNNEL_SERVER_ALIVE_COUNT_MAX)
  if (env.LLM_TUNNEL_STARTUP_TIMEOUT_MS) cfg.startupTimeoutMs = Number(env.LLM_TUNNEL_STARTUP_TIMEOUT_MS)
  if (env.LLM_TUNNEL_REQUIRED_AGENT_KEY_FINGERPRINT) cfg.requiredAgentKeyFingerprint = env.LLM_TUNNEL_REQUIRED_AGENT_KEY_FINGERPRINT
  if (env.LLM_TUNNEL_LOG) cfg.logFile = env.LLM_TUNNEL_LOG
  return cfg
}

function log(cfg: TunnelConfig, message: string): void {
  const line = `${new Date().toISOString()} [llm-tunnel] ${message}\n`
  try {
    mkdirSync(dirname(cfg.logFile), { recursive: true })
    appendFileSync(cfg.logFile, line)
  } catch {
    // logging must never break the plugin
  }
  console.error(line.trimEnd())
}

// Any HTTP answer, including 401, proves the local forward and the remote
// listener are both alive. Only transport errors mean the tunnel is broken.
function probe(cfg: TunnelConfig): Promise<boolean> {
  return new Promise((resolve) => {
    let settled = false
    const finish = (ok: boolean) => {
      if (settled) return
      settled = true
      clearTimeout(hard)
      resolve(ok)
    }

    const req = request(
      {
        host: "127.0.0.1",
        port: cfg.localPort,
        path: "/v1/models",
        method: "GET",
        timeout: 4_000,
      },
      (res) => {
        res.resume()
        finish(true)
      },
    )

    // Hard backstop in case the request timeout event never fires.
    const hard = setTimeout(() => {
      try {
        req.destroy()
      } catch {}
      finish(false)
    }, 5_000)
    hard.unref?.()

    req.on("timeout", () => {
      req.destroy()
      finish(false)
    })
    req.on("error", () => finish(false))
    req.end()
  })
}

function validToken(value: string | undefined): value is string {
  return !!value && /^[A-Za-z0-9_.@:-]+$/.test(value)
}

function agentHasKey(fingerprint: string): Promise<boolean | null> {
  return new Promise((resolve) => {
    const proc = spawn("ssh-add", ["-l"], { stdio: ["ignore", "pipe", "pipe"] })
    let out = ""
    let err = ""
    let settled = false
    const finish = (v: boolean | null) => {
      if (settled) return
      settled = true
      clearTimeout(hard)
      resolve(v)
    }

    proc.stdout.on("data", (buf: Buffer) => {
      out += buf.toString()
    })
    proc.stderr.on("data", (buf: Buffer) => {
      err += buf.toString()
    })
    proc.on("error", () => finish(null))
    proc.on("exit", (code) => {
      const text = `${out}\n${err}`
      if (code === 0) {
        finish(text.includes(fingerprint))
        return
      }
      // "The agent has no identities." is exit code 1; treat as "known missing".
      if (code === 1 && /no identities|the agent has no identities/i.test(text)) {
        finish(false)
        return
      }
      // No agent/socket or other error: unknown (do not spam auth attempts).
      finish(null)
    })

    const hard = setTimeout(() => {
      try {
        proc.kill("SIGKILL")
      } catch {}
      finish(null)
    }, 2_000)
    hard.unref?.()
  })
}

export const LlmTunnelPlugin = {
  id: "llm-tunnel",
  async setup(_ctx: any) {
    const cfg = loadConfig()
    if (!cfg.enabled) {
      log(cfg, "disabled")
      return
    }
    // No tunnel needed when this machine is the tunnel target itself
    // (e.g. the GPU box deserts.mwaaa.fr runs OpenCode directly on 8080).
    const target = cfg.host.trim().toLowerCase()
    if (target && target === hostname().trim().toLowerCase()) {
      log(cfg, `running on ${cfg.host}; no tunnel needed`)
      return
    }
    if (!validToken(cfg.host) || (cfg.user && !validToken(cfg.user))) {
      log(cfg, `refusing unsafe host/user value: ${JSON.stringify({ host: cfg.host, user: cfg.user })}`)
      return
    }
    if (!Number.isInteger(cfg.localPort) || cfg.localPort < 1 || cfg.localPort > 65535) {
      log(cfg, `invalid localPort ${cfg.localPort}`)
      return
    }

    let child: ChildProcess | null = null
    let stopping = false
    let attempts = 0
    let failures = 0
    let timer: ReturnType<typeof setTimeout> | null = null
    let monitor: ReturnType<typeof setInterval> | null = null
    let startupLimit: ReturnType<typeof setTimeout> | null = null

    const args = [
      "-N",
      "-T",
      "-o", "BatchMode=yes",
      "-o", "ExitOnForwardFailure=yes",
      "-o", `ServerAliveInterval=${cfg.serverAliveIntervalSec}`,
      "-o", `ServerAliveCountMax=${cfg.serverAliveCountMax}`,
      "-o", "TCPKeepAlive=yes",
      "-o", `ConnectTimeout=${cfg.connectTimeoutSec}`,
      "-L", `127.0.0.1:${cfg.localPort}:${cfg.remoteHost}:${cfg.remotePort}`,
    ]
    if (cfg.user) args.push("-l", cfg.user)
    args.push(cfg.host)

    const clearTimers = () => {
      if (timer) clearTimeout(timer)
      if (monitor) clearInterval(monitor)
      if (startupLimit) clearTimeout(startupLimit)
      timer = null
      monitor = null
      startupLimit = null
    }

    const schedule = (delay: number) => {
      if (stopping) return
      if (timer) clearTimeout(timer)
      timer = setTimeout(start, delay)
      timer.unref?.()
    }

    const stopChild = () => {
      if (!child) return
      const dying = child
      child = null
      try {
        dying.kill("SIGTERM")
      } catch {}
      const force = setTimeout(() => {
        try {
          dying.kill("SIGKILL")
        } catch {}
      }, 3_000)
      force.unref?.()
    }

    const start = async () => {
      if (stopping || child) return
      if (await probe(cfg)) {
        // A tunnel (or another service) already answers on the port.
        log(cfg, `port ${cfg.localPort} already healthy; not starting ssh`)
        failures = 0
        attempts = 0
        return
      }

      if (cfg.requiredAgentKeyFingerprint) {
        const hasKey = await agentHasKey(cfg.requiredAgentKeyFingerprint)
        if (hasKey === false) {
          log(cfg, `waiting for ssh-agent key ${cfg.requiredAgentKeyFingerprint}; not attempting auth`)
          schedule(Math.max(5_000, cfg.intervalMs))
          return
        }
        if (hasKey === null) {
          log(cfg, `ssh-agent state unknown for ${cfg.requiredAgentKeyFingerprint}; will retry`)
          schedule(Math.max(5_000, cfg.intervalMs))
          return
        }
      }

      const startedAt = Date.now()
      log(cfg, `connecting ${cfg.host} 127.0.0.1:${cfg.localPort} -> ${cfg.remoteHost}:${cfg.remotePort}`)
      const proc = spawn("ssh", args, { stdio: ["ignore", "ignore", "pipe"] })
      child = proc
      let startupHealthy = false

      // If ssh hangs during connect/handshake (common on unstable networks),
      // force-kill it so we can retry instead of waiting forever.
      if (startupLimit) clearTimeout(startupLimit)
      startupLimit = setTimeout(() => {
        if (stopping || child !== proc || startupHealthy) return
        void probe(cfg).then((ok) => {
          if (stopping || child !== proc) return
          if (ok) {
            startupHealthy = true
            failures = 0
            attempts = 0
            log(cfg, "tunnel healthy (startup probe)")
            return
          }
          log(cfg, `ssh startup exceeded ${cfg.startupTimeoutMs}ms; killing hung session`)
          stopChild()
        })
      }, cfg.startupTimeoutMs)
      startupLimit.unref?.()

      proc.stderr?.on("data", (buf: Buffer) => {
        const text = buf.toString().trim()
        if (text) log(cfg, `ssh: ${text.replace(/\s+/g, " ").slice(0, 400)}`)
      })

      proc.on("error", (err) => {
        log(cfg, `ssh spawn failed: ${String(err)}`)
      })

      proc.on("exit", (code, signal) => {
        if (startupLimit) clearTimeout(startupLimit)
        startupLimit = null
        const uptime = Date.now() - startedAt
        if (child === proc) child = null
        if (stopping) return
        // A session that stayed up for a while counts as healthy; reset the
        // backoff so the next outage reconnects quickly.
        if (uptime > 60_000) attempts = 0
        attempts = Math.min(attempts + 1, 5)
        const delay = Math.min(30_000, 1_000 * 2 ** (attempts - 1)) + Math.floor(Math.random() * 1_000)
        log(cfg, `ssh exited (code=${code ?? "null"}, signal=${signal ?? "null"}); retrying in ${Math.round(delay / 1000)}s`)
        schedule(delay)
      })

      // Give ssh a moment to bind the forward before the first health check.
      await new Promise((r) => setTimeout(r, 1_500))
      if (stopping || child !== proc) return
      if (await probe(cfg)) {
        startupHealthy = true
        clearTimeout(startupLimit)
        attempts = 0
        failures = 0
        log(cfg, "tunnel healthy")
      }
    }

    const check = async () => {
      if (stopping) return
      if (!child) {
        if (!timer) schedule(0)
        return
      }
      if (await probe(cfg)) {
        failures = 0
        return
      }
      failures += 1
      log(cfg, `health check failed (${failures}/2)`)
      if (failures >= 2) {
        failures = 0
        log(cfg, "tunnel hung; recycling ssh")
        stopChild()
        schedule(0)
      }
    }

    const cleanup = async () => {
      stopping = true
      clearTimers()
      stopChild()
      log(cfg, "stopped")
    }

    // Start without blocking plugin load.
    void start().catch((err) => log(cfg, `start failed: ${String(err)}`))
    monitor = setInterval(() => void check().catch(() => {}), Math.max(5_000, cfg.intervalMs))
    monitor.unref?.()

    return cleanup
  },
}

export default LlmTunnelPlugin
