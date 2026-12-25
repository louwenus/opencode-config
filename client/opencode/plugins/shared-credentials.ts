// shared-credentials — keep OpenCode /connect credentials shared per launcher
// user without sharing the workspace database.
//
// The launcher creates per-workspace state under ~/sessions/<workspace-key>
// (XDG_STATE_HOME / XDG_DATA_HOME) and a private per-launcher shared directory
// ~/sessions/shared/<launcher-user> (passed as OPENCODE_SHARED_STATE_DIR).
// OpenCode 2 stores /connect credentials in each workspace's SQLite database,
// so this plugin mirrors them through the local server's /api/credential
// routes and the per-launcher shared file:
//
//   ~/sessions/shared/<launcher-user>/credentials.json  (mode 0600)
//
// The file uses the same array format as `opencode auth export` / `import`.
// Polling (rather than event hooks) keeps it reliable for API/CLI/TUI changes
// and lets already-running workspaces pick up changes from other workspaces.
// Set OPENCODE_SHARED_CREDENTIALS_DISABLED=1 to disable; tests can lower the
// poll interval with OPENCODE_SHARED_CREDENTIALS_POLL_MS.
import {
  chmodSync,
  closeSync,
  constants as fsConstants,
  existsSync,
  fsyncSync,
  lstatSync,
  mkdirSync,
  openSync,
  readFileSync,
  renameSync,
  rmdirSync,
  unlinkSync,
  writeFileSync,
} from "node:fs"
import { homedir } from "node:os"
import { join } from "node:path"

type Credential = {
  id: string
  integrationID: string
  label: string
  active: boolean
  value: unknown
}

const SHARED_DIR = process.env.OPENCODE_SHARED_STATE_DIR || ""
const SHARED_FILE = SHARED_DIR ? join(SHARED_DIR, "credentials.json") : ""
const LOCK_DIR = SHARED_DIR ? join(SHARED_DIR, ".credentials.lock") : ""
const POLL_MS = (() => {
  const raw = Number(process.env.OPENCODE_SHARED_CREDENTIALS_POLL_MS || "")
  return Number.isFinite(raw) && raw >= 250 ? Math.floor(raw) : 1500
})()

class HttpError extends Error {
  status: number
  constructor(message: string, status: number) {
    super(message)
    this.status = status
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

function canonicalValue(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(canonicalValue)
  if (value && typeof value === "object") {
    const out: Record<string, unknown> = {}
    for (const key of Object.keys(value as Record<string, unknown>).sort()) {
      out[key] = canonicalValue((value as Record<string, unknown>)[key])
    }
    return out
  }
  return value
}

function normalizeCredential(raw: any): Credential | null {
  if (!raw || typeof raw !== "object") return null
  if (typeof raw.id !== "string" || !raw.id) return null
  if (typeof raw.integrationID !== "string" || !raw.integrationID) return null
  if (!raw.value || typeof raw.value !== "object") return null
  return {
    id: raw.id,
    integrationID: raw.integrationID,
    label: typeof raw.label === "string" ? raw.label : "",
    active: Boolean(raw.active),
    value: canonicalValue(raw.value),
  }
}

function normalizeList(raw: unknown): Credential[] {
  if (!Array.isArray(raw)) return []
  const byID = new Map<string, Credential>()
  for (const item of raw) {
    const entry = normalizeCredential(item)
    if (entry) byID.set(entry.id, entry)
  }
  return [...byID.values()].sort((a, b) => a.id.localeCompare(b.id))
}

function encodeCredential(entry: Credential): string {
  return JSON.stringify({
    id: entry.id,
    integrationID: entry.integrationID,
    label: entry.label,
    active: entry.active,
    value: canonicalValue(entry.value),
  })
}

function toMap(entries: Credential[]): Map<string, Credential> {
  return new Map(entries.map((entry) => [entry.id, entry]))
}

function mapToSorted(map: Map<string, Credential>): Credential[] {
  return [...map.values()].sort((a, b) => a.id.localeCompare(b.id))
}

function mergeLocalEntry(next: Map<string, Credential>, entry: Credential): void {
  next.set(entry.id, entry)
  if (!entry.active) return
  // OpenCode keeps one active credential per integration. Mirror that in the
  // shared snapshot so concurrent workspace writes cannot leave two active.
  for (const [id, other] of next) {
    if (id === entry.id || other.integrationID !== entry.integrationID || !other.active) continue
    next.set(id, { ...other, active: false })
  }
}

function sameEntries(a: Credential[], b: Credential[]): boolean {
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    if (encodeCredential(a[i]) !== encodeCredential(b[i])) return false
  }
  return true
}

function ensureSharedDir(): void {
  let stat
  try {
    stat = lstatSync(SHARED_DIR)
  } catch (error: any) {
    if (error?.code !== "ENOENT") throw error
    mkdirSync(SHARED_DIR, { recursive: true, mode: 0o700 })
    stat = lstatSync(SHARED_DIR)
  }
  if (stat.isSymbolicLink() || !stat.isDirectory()) {
    throw new Error("shared state path is not a directory")
  }
  if (typeof process.getuid === "function" && stat.uid !== process.getuid()) {
    throw new Error("shared state directory is not owned by the current user")
  }
  chmodSync(SHARED_DIR, 0o700)
}

function readSharedUnlocked(): { exists: boolean; entries: Credential[] } {
  let text: string
  try {
    const stat = lstatSync(SHARED_FILE)
    if (stat.isSymbolicLink() || !stat.isFile()) {
      throw new Error("shared credentials file is not a regular file")
    }
    text = readFileSync(SHARED_FILE, "utf8")
  } catch (error: any) {
    if (error?.code === "ENOENT") return { exists: false, entries: [] }
    throw error
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(text)
  } catch {
    throw new Error("shared credentials file is invalid JSON; leaving it untouched")
  }
  if (!Array.isArray(parsed)) {
    throw new Error("shared credentials file is not an array; leaving it untouched")
  }
  return { exists: true, entries: normalizeList(parsed) }
}

function writeSharedUnlocked(entries: Credential[]): void {
  const tmp = join(SHARED_DIR, `.credentials.${process.pid}.${Date.now()}.tmp`)
  const data = `${JSON.stringify(entries, null, 2)}\n`
  const fd = openSync(
    tmp,
    fsConstants.O_WRONLY | fsConstants.O_CREAT | fsConstants.O_EXCL | fsConstants.O_NOFOLLOW,
    0o600,
  )
  try {
    writeFileSync(fd, data, "utf8")
    fsyncSync(fd)
  } finally {
    closeSync(fd)
  }
  try {
    renameSync(tmp, SHARED_FILE)
  } catch (error) {
    try {
      unlinkSync(tmp)
    } catch {
      // ignore cleanup errors
    }
    throw error
  }
}

async function withSharedLock<T>(fn: () => T | Promise<T>): Promise<T> {
  const deadline = Date.now() + 4000
  for (;;) {
    try {
      mkdirSync(LOCK_DIR, { mode: 0o700 })
      break
    } catch (error: any) {
      if (error?.code !== "EEXIST") throw error
      try {
        const stat = lstatSync(LOCK_DIR)
        if (Date.now() - stat.mtimeMs > 10_000) {
          try {
            rmdirSync(LOCK_DIR)
          } catch {
            // another process may have released or refreshed it
          }
          continue
        }
      } catch (statError: any) {
        if (statError?.code === "ENOENT") continue
        throw statError
      }
      if (Date.now() > deadline) {
        throw new Error("timed out waiting for the shared credentials lock")
      }
      await sleep(25 + Math.floor(Math.random() * 50))
    }
  }
  try {
    return await fn()
  } finally {
    try {
      rmdirSync(LOCK_DIR)
    } catch {
      // ignore release errors
    }
  }
}

function serviceRegistration(): { url: string; password?: string } {
  const stateHome = process.env.XDG_STATE_HOME || join(homedir(), ".local", "state")
  const path = join(stateHome, "opencode", "service.json")
  if (!existsSync(path)) throw new Error("workspace service is not ready")
  const registration = JSON.parse(readFileSync(path, "utf8"))
  if (!registration || typeof registration.url !== "string") {
    throw new Error("workspace service registration is invalid")
  }
  return registration
}

async function api<T = unknown>(method: string, path: string, body?: unknown): Promise<T> {
  const registration = serviceRegistration()
  const headers: Record<string, string> = {}
  if (registration.password !== undefined) {
    headers.Authorization = `Basic ${Buffer.from(`opencode:${registration.password}`).toString("base64")}`
  }
  if (body !== undefined) headers["Content-Type"] = "application/json"
  const response = await fetch(new URL(path, registration.url), {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
    signal: AbortSignal.timeout(5000),
  })
  const text = await response.text()
  if (!response.ok) {
    throw new HttpError(
      `${method} ${path} failed with HTTP ${response.status}${text ? `: ${text.slice(0, 200)}` : ""}`,
      response.status,
    )
  }
  if (!text) return undefined as T
  const parsed = JSON.parse(text)
  return (parsed && typeof parsed === "object" && "data" in parsed ? parsed.data : parsed) as T
}

async function listLocal(): Promise<Credential[]> {
  return normalizeList(await api("GET", "/api/credential"))
}

async function createLocal(entry: Credential): Promise<void> {
  await api("POST", "/api/credential", {
    id: entry.id,
    integrationID: entry.integrationID,
    label: entry.label,
    value: entry.value,
    activate: entry.active,
  })
}

async function updateLabelLocal(id: string, label: string): Promise<void> {
  await api("PATCH", `/api/credential/${encodeURIComponent(id)}`, { label })
}

async function activateLocal(id: string): Promise<void> {
  await api("POST", `/api/credential/${encodeURIComponent(id)}/activate`)
}

async function removeLocal(id: string): Promise<void> {
  await api("DELETE", `/api/credential/${encodeURIComponent(id)}`)
}

// Encoded credentials from the last shared snapshot applied to this workspace.
// Comparing local reads against this baseline detects only real local changes,
// rather than treating credentials imported from other workspaces as new.
let previousLocal: Map<string, string> | null = null
let lastWarning = ""

function warn(message: string): void {
  if (message === lastWarning) return
  lastWarning = message
  console.error(`[shared-credentials] ${message}`)
}

async function applyShared(localList: Credential[], sharedList: Credential[]): Promise<void> {
  const local = toMap(localList)
  const shared = toMap(sharedList)

  // Local credentials removed from the shared snapshot were logged out in
  // another workspace (or are no longer authoritative here).
  for (const id of local.keys()) {
    if (shared.has(id)) continue
    try {
      await removeLocal(id)
    } catch (error) {
      if (!(error instanceof HttpError) || error.status !== 404) throw error
    }
  }

  const activatedByCreate = new Set<string>()
  for (const entry of sharedList) {
    const current = local.get(entry.id)
    if (!current) {
      try {
        await createLocal(entry)
        if (entry.active) activatedByCreate.add(entry.id)
      } catch (error) {
        if (error instanceof HttpError && error.status === 409) continue
        throw error
      }
      continue
    }
    if (encodeCredential(current) === encodeCredential(entry)) continue

    const valueChanged =
      current.integrationID !== entry.integrationID ||
      JSON.stringify(current.value) !== JSON.stringify(entry.value)
    try {
      if (valueChanged) {
        await removeLocal(entry.id)
        await createLocal(entry)
        if (entry.active) activatedByCreate.add(entry.id)
      } else if (current.label !== entry.label) {
        await updateLabelLocal(entry.id, entry.label)
      }
    } catch (error) {
      if (error instanceof HttpError && (error.status === 404 || error.status === 409)) continue
      throw error
    }
  }

  // Activate last so switching accounts in one workspace converges all other
  // workspaces to the shared active credential.
  for (const entry of sharedList) {
    if (!entry.active) continue
    if (activatedByCreate.has(entry.id)) continue
    const current = local.get(entry.id)
    if (current?.active === true) continue
    try {
      await activateLocal(entry.id)
    } catch (error) {
      if (error instanceof HttpError && error.status === 404) continue
      throw error
    }
  }
}

async function syncOnce(): Promise<void> {
  if (!SHARED_DIR) return
  const localList = await listLocal()
  const localMap = toMap(localList)

  const sharedList = await withSharedLock(() => {
    const current = readSharedUnlocked()
    const next = toMap(current.entries)

    if (!current.exists) {
      // First run for this launcher user: seed the shared store from existing
      // workspace credentials, then keep it authoritative. Once the file
      // exists, stale credentials in an offline workspace must not resurrect
      // credentials another workspace removed.
      for (const entry of localMap.values()) mergeLocalEntry(next, entry)
      const nextList = mapToSorted(next)
      writeSharedUnlocked(nextList)
      return nextList
    }

    if (previousLocal !== null) {
      const ids = new Set([...previousLocal.keys(), ...localMap.keys()])
      for (const id of ids) {
        const localEntry = localMap.get(id)
        const before = previousLocal.get(id)
        const now = localEntry ? encodeCredential(localEntry) : undefined
        if (now === before) continue
        if (localEntry) mergeLocalEntry(next, localEntry)
        else next.delete(id)
      }
    }

    const nextList = mapToSorted(next)
    if (!sameEntries(current.entries, nextList)) writeSharedUnlocked(nextList)
    return nextList
  })

  await applyShared(localList, sharedList)
  previousLocal = new Map(sharedList.map((entry) => [entry.id, encodeCredential(entry)]))
}

export const SharedCredentialsPlugin = {
  id: "shared-credentials",
  async setup(_ctx: any) {
    if (process.env.OPENCODE_SHARED_CREDENTIALS_DISABLED === "1") return
    if (!SHARED_DIR) return
    try {
      ensureSharedDir()
    } catch (error) {
      console.error(`[shared-credentials] disabled: ${String(error instanceof Error ? error.message : error)}`)
      return
    }

    let stopped = false
    let running = false
    let timer: ReturnType<typeof setTimeout> | undefined

    const schedule = () => {
      if (stopped) return
      timer = setTimeout(() => void run(), POLL_MS)
    }
    const run = async () => {
      if (stopped || running) return
      running = true
      try {
        await syncOnce()
        lastWarning = ""
      } catch (error) {
        warn(String(error instanceof Error ? error.message : error))
      } finally {
        running = false
        schedule()
      }
    }

    void run()
    return () => {
      stopped = true
      if (timer !== undefined) clearTimeout(timer)
    }
  },
}

export default SharedCredentialsPlugin
