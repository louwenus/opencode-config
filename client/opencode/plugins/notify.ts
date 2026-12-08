import { execFile } from "node:child_process"

// Desktop notifications, mirroring the Claude Code hooks in ~/.claude/settings.json:
// a question for the user, and a finished turn ("Plan ready" when the plan agent
// finished, since opencode's plan agent has no separate approval step). Silent
// for permission prompts and idle. OC_NO_NOTIFY=1 (set by ~/script/oc-delegate)
// turns it off.
function notify(body: string) {
  if (process.env.OC_NO_NOTIFY === "1") return
  try {
    execFile("notify-send", ["-a", "OpenCode", "-i", "utilities-terminal", "OpenCode", body], () => {})
  } catch (e) {
    // Silently fail if notify-send is not available
  }
}

async function getSession(ctx: any, sessionID: unknown): Promise<any> {
  if (typeof sessionID !== "string") return undefined
  try {
    return await ctx?.session?.get?.({ sessionID })
  } catch {
    return undefined
  }
}

async function onQuestion(ctx: any, e: any) {
  if (e?.tool !== "question") return
  if ((await getSession(ctx, e?.sessionID))?.parentID) return
  const question = e?.input?.questions?.[0]?.question
  notify(typeof question === "string" && question.trim() ? question : "Question waiting")
}

const notifiedSessions = new Set<string>();

async function onDone(ctx: any, event: any) {
  const sessionID = event?.data?.sessionID;
  if (typeof sessionID !== "string") return;

  const session = await getSession(ctx, sessionID);
  if (!session || session.parentID) return;

  if (notifiedSessions.has(sessionID)) return;

  notify(session.agent === "plan" ? "Plan ready for review" : "Done");
  notifiedSessions.add(sessionID);
}

const NotifyPlugin = {
  id: "notify",

  async setup(ctx: any) {
    if (process.env.OC_NO_NOTIFY === "1") return

    await ctx?.tool?.hook?.("execute.before", (e: any) => {
      onQuestion(ctx, e).catch(() => {})
    })

    const controller = new AbortController()
    void (async () => {
      for await (const event of ctx.event.subscribe({
        signal: controller.signal,
        types: ["session.execution.succeeded"],
      })) {
        onDone(ctx, event).catch(() => {})
      }
    })().catch(() => {})
    return () => controller.abort()
  },
}

export default NotifyPlugin
export { NotifyPlugin }
