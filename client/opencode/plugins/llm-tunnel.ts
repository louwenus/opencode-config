// llm-tunnel — keep SSH tunnels to the llama.cpp server and SearXNG alive.
//
// Loaded automatically by OpenCode from ~/.config/opencode/plugins/.
// On service start it opens local forwards and then health-checks them. If an
// ssh process dies, or a forwarded HTTP endpoint stops answering, it kills
// the stale session and reconnects with capped exponential backoff. Each
// forward is supervised independently, so a failure on one port never takes
// the other down.
//
// Defaults match README.md and client/opencode/opencode.json:
//   local  127.0.0.1:8080  ->  remote 127.0.0.1:8080  llama.cpp (provider)
//   local  127.0.0.1:8888  ->  remote 127.0.0.1:8888  SearXNG   (web search)
//   (the local ports match what opencode.json talks to — the static config
//   only ever uses 127.0.0.1: direct on deserts, tunneled elsewhere; SearXNG
//   sees tunneled clients as loopback, so its limiter passes them unlimited)
//
// Optional config: ~/.config/opencode/llm-tunnel.json
//   {
//     "enabled": true,
//     "host": "deserts.mwaaa.fr",
//     "user": "mwa",
//     "localPort": 8080,
//     "remoteHost": "127.0.0.1",
//     "remotePort": 8080,
//     "searchLocalPort": 8888,
//     "searchRemotePort": 8888,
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
//   LLM_TUNNEL_SEARCH_LOCAL_PORT, LLM_TUNNEL_SEARCH_REMOTE_PORT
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
  // SearXNG forward — the searxng web-search plugin talks to
  // http://127.0.0.1:8888/search (direct on deserts, tunneled elsewhere).
  searchLocalPort: number
  searchRemotePort: number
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
  // Must match the searxng plugin URL in opencode.json (8888).
  searchLocalPort: 8888,
  searchRemotePort: 8888,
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
  if (env.LLM_TUNNEL_SEARCH_LOCAL_PORT) cfg.searchLocalPort = Number(env.LLM_TUNNEL_SEARCH_LOCAL_PORT)
  if (env.LLM_TUNNEL_SEARCH_REMOTE_PORT) cfg.searchRemotePort = Number(env.LLM_TUNNEL_SEARCH_REMOTE_PORT)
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
function probePort(port: number, path: string): Promise<boolean> {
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
        port,
        path,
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
    const ports: Array<[string, number]> = [
      ["localPort", cfg.localPort],
      ["searchLocalPort", cfg.searchLocalPort],
    ]
    for (const [name, port] of ports) {
      if (!Number.isInteger(port) || port < 1 || port > 65535) {
        log(cfg, `invalid ${name} ${port}`)
        return
      }
    }

    let stopping = false
    const stops: Array<() => void> = []
    const checks: Array<() => Promise<void>> = []

    // Each forward gets its own ssh child and its own supervision state, so a
    // port conflict on one forward (e.g. a manual tunnel.sh already bound the
    // port) never takes the other one down.
    const manage = (name: string, localPort: number, remotePort: number, probePath: string) => {
      let child: ChildProcess | null = null
      let attempts = 0
      let failures = 0
      let timer: ReturnType<typeof setTimeout> | null = null
      let startupLimit: ReturnType<typeof setTimeout> | null = null

      const args = [
        "-N",
        "-T",
        "-o", "BatchMode=yes",
        // Never attach to a shared ControlMaster socket: its lifetime is
        // independent of this plugin, so the ssh child can exit 0 while the
        // forward silently dies later with no process left to supervise.
        "-o", "ControlMaster=no",
        "-o", "ControlPath=none",
        "-o", "ExitOnForwardFailure=yes",
        "-o", `ServerAliveInterval=${cfg.serverAliveIntervalSec}`,
        "-o", `ServerAliveCountMax=${cfg.serverAliveCountMax}`,
        "-o", "TCPKeepAlive=yes",
        "-o", `ConnectTimeout=${cfg.connectTimeoutSec}`,
        "-L", `127.0.0.1:${localPort}:${cfg.remoteHost}:${remotePort}`,
      ]
      if (cfg.user) args.push("-l", cfg.user)
      args.push(cfg.host)

      const schedule = (delay: number) => {
        if (stopping) return
        if (timer) clearTimeout(timer)
        timer = setTimeout(() => {
          timer = null
          void start().catch((err) => log(cfg, `${name}: start failed: ${String(err)}`))
        }, delay)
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
        if (await probePort(localPort, probePath)) {
          // A tunnel (or another service) already answers on the port.
          log(cfg, `${name}: 127.0.0.1:${localPort} already healthy; not starting ssh`)
          failures = 0
          attempts = 0
          return
        }

        if (cfg.requiredAgentKeyFingerprint) {
          const hasKey = await agentHasKey(cfg.requiredAgentKeyFingerprint)
          if (hasKey === false) {
            log(cfg, `${name}: waiting for ssh-agent key ${cfg.requiredAgentKeyFingerprint}; not attempting auth`)
            schedule(Math.max(5_000, cfg.intervalMs))
            return
          }
          if (hasKey === null) {
            log(cfg, `${name}: ssh-agent state unknown for ${cfg.requiredAgentKeyFingerprint}; will retry`)
            schedule(Math.max(5_000, cfg.intervalMs))
            return
          }
        }

        const startedAt = Date.now()
        log(cfg, `${name}: connecting ${cfg.host} 127.0.0.1:${localPort} -> ${cfg.remoteHost}:${remotePort}`)
        const proc = spawn("ssh", args, { stdio: ["ignore", "ignore", "pipe"] })
        child = proc
        let startupHealthy = false

        // If ssh hangs during connect/handshake (common on unstable networks),
        // force-kill it so we can retry instead of waiting forever.
        if (startupLimit) clearTimeout(startupLimit)
        startupLimit = setTimeout(() => {
          if (stopping || child !== proc || startupHealthy) return
          void probePort(localPort, probePath).then((ok) => {
            if (stopping || child !== proc) return
            if (ok) {
              startupHealthy = true
              failures = 0
              attempts = 0
              log(cfg, `${name}: tunnel healthy (startup probe)`)
              return
            }
            log(cfg, `${name}: ssh startup exceeded ${cfg.startupTimeoutMs}ms; killing hung session`)
            stopChild()
          })
        }, cfg.startupTimeoutMs)
        startupLimit.unref?.()

        proc.stderr?.on("data", (buf: Buffer) => {
          const text = buf.toString().trim()
          if (text) log(cfg, `${name} ssh: ${text.replace(/\s+/g, " ").slice(0, 400)}`)
        })

        proc.on("error", (err) => {
          log(cfg, `${name}: ssh spawn failed: ${String(err)}`)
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
          log(cfg, `${name}: ssh exited (code=${code ?? "null"}, signal=${signal ?? "null"}); retrying in ${Math.round(delay / 1000)}s`)
          schedule(delay)
        })

        // Give ssh a moment to bind the forward before the first health check.
        await new Promise((r) => setTimeout(r, 1_500))
        if (stopping || child !== proc) return
        if (await probePort(localPort, probePath)) {
          startupHealthy = true
          if (startupLimit) clearTimeout(startupLimit)
          startupLimit = null
          attempts = 0
          failures = 0
          log(cfg, `${name}: tunnel healthy`)
        }
      }

      const check = async () => {
        if (stopping) return
        if (!child) {
          if (timer) return
          // A healthy forward owned by something else (or a leftover session)
          // needs no ssh child; if it disappears, reconnect on the next tick.
          if (await probePort(localPort, probePath)) return
          schedule(0)
          return
        }
        if (await probePort(localPort, probePath)) {
          failures = 0
          return
        }
        failures += 1
        log(cfg, `${name}: health check failed (${failures}/2)`)
        if (failures >= 2) {
          failures = 0
          log(cfg, `${name}: tunnel hung; recycling ssh`)
          stopChild()
          schedule(0)
        }
      }
      const stop = () => {
        if (timer) clearTimeout(timer)
        timer = null
        if (startupLimit) clearTimeout(startupLimit)
        startupLimit = null
        stopChild()
      }
      stops.push(stop)
      checks.push(check)
      void start().catch((err) => log(cfg, `${name}: start failed: ${String(err)}`))
      return check
    }

    // llama.cpp provider forward.
    manage("llm", cfg.localPort, cfg.remotePort, "/health")
    // SearXNG web-search forward (the searxng plugin in opencode.json points
    // at http://127.0.0.1:8888/search; on deserts it is reached directly).
    manage("search", cfg.searchLocalPort, cfg.searchRemotePort, "/")

    let monitor: ReturnType<typeof setInterval> | null = null
    monitor = setInterval(() => {
      for (const check of checks) void check().catch(() => {})
    }, Math.max(5_000, cfg.intervalMs))
    monitor.unref?.()

    const cleanup = async () => {
      stopping = true
      if (monitor) clearInterval(monitor)
      monitor = null
      for (const stop of stops) stop()
      log(cfg, "stopped")
    }

    return cleanup
  },
}

export default LlmTunnelPlugin
