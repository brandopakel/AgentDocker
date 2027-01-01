// AgentDocker OpenCode 2 server plug-in.
// Installed by agentdocker setup opencode. The server runs this plug-in once
// per location, not once per terminal or per conversation. Never use its PID
// alone to pick a recipient. No network client or idle delivery lives here.
import { spawnSync } from "node:child_process"

const AGENTDOCKER = "__AGENTDOCKER__"

function hook(event) {
  const run = spawnSync(AGENTDOCKER, ["hook", "opencode"], {
    input: JSON.stringify(event),
    encoding: "utf8",
    timeout: 8000,
  })
  if (run.error?.code === "ETIMEDOUT" && event.hook_event_name === "PreToolUse") {
    throw new Error("AgentDocker could not confirm the edit lease. Try again.")
  }
  if (run.status !== 0 || !run.stdout?.trim()) return
  try {
    return JSON.parse(run.stdout)
  } catch {
    return
  }
}

// A local provider may include credentials in its URL. Only forward the two
// name fields, subject to the daemon's plain-choice length and alphabet.
function label(model) {
  const { providerID, id } = model ?? {}
  const valid = s => typeof s === "string" && /^[A-Za-z0-9_][A-Za-z0-9_.-]*$/.test(s)
  if (!valid(providerID) || typeof id !== "string" || !/^[A-Za-z0-9_][A-Za-z0-9_.:/-]*$/.test(id)
      || id.includes("//") || id.includes(":/")) return
  const name = providerID + "/" + id
  if (name.length <= 64) return name
}

async function rootOf(ctx, sessionID) {
  const seen = new Set()
  let id = sessionID
  while (id && !seen.has(id) && seen.size < 32) {
    seen.add(id)
    const info = await ctx.session.get({ sessionID: id })
    if (info?.id !== id || info.location?.directory !== ctx.location.directory) return
    if (info.parentID === undefined) return id
    id = info.parentID
  }
}

function translate(tool, input) {
  if (tool === "patch") {
    // OpenCode trims hunk paths. Normalize only the headers passed to
    // AgentDocker, never the patch the provider will actually apply.
    const text = input?.patchText
    let updating = false
    const command = typeof text === "string" && text.split("\n").map(line => {
      // Inside an update a leading space marks context, even if the
      // rest of the line looks exactly like a file header.
      const candidate = updating ? line.trimEnd() : line.trim()
      const header = /^\*\*\* (Update File|Add File|Delete File|Move to): (.+)$/s.exec(candidate)
      if (!header) return line
      if (header[1] !== "Move to") updating = header[1] === "Update File"
      return "*** " + header[1] + ": " + header[2].trim()
    }).join("\n")
    return ["apply_patch", { command }]
  }
  if (tool === "edit" || tool === "write" || tool === "read") {
    return [tool[0].toUpperCase() + tool.slice(1), { file_path: input?.path }]
  }
}

export default {
  id: "agentdocker",
  async setup(ctx) {
    const version = ctx.app?.version
    if (typeof version !== "string" || !/^2\./.test(version) || !ctx.location?.directory) return
    // Without get, even a valid-looking id may belong to a child. Never
    // attribute an edit, model or prompt to a guessed root.
    if (typeof ctx.session?.get !== "function") return
    const missing = []
    const sessions = new Map()
    const send = (session_id, hook_event_name, fields = {}) =>
      hook({ session_id, hook_event_name, cwd: ctx.location.directory, opencode_v2: true,
        opencode_missing: missing, ...fields })
    function register(id) {
      if (!sessions.has(id)) {
        const answer = send(id, "SessionStart")
        if (!answer?.agentdocker?.agent) return
        sessions.set(id, { orientation: answer })
      }
      return sessions.get(id)
    }

    // Probe the hooks independently. Losing step events costs the model
    // report, but does not turn off the pre-edit check.
    async function attach(owner, name, callback) {
      try {
        await owner.hook(name, callback)
      } catch {
        missing.push(name)
      }
    }
    await attach(ctx.session, "prompt", async ({ sessionID, prompt }) => {
      if (await rootOf(ctx, sessionID) !== sessionID) return
      const session = register(sessionID)
      if (session) session.prompt = send(sessionID, "UserPromptSubmit", { prompt: prompt.text })
    })
    await attach(ctx.session, "context", async ({ sessionID, system }) => {
      if (await rootOf(ctx, sessionID) !== sessionID) return
      const session = register(sessionID)
      if (!session) return
      session.told = []
      for (const answer of [session.orientation, session.prompt]) {
        const text = answer?.hookSpecificOutput?.additionalContext
        if (text) {
          system.push({ type: "text", text })
          session.told.push(...(answer.agentdocker?.told ?? []))
        }
      }
    })

    async function toolCall(data, before) {
      const mapped = translate(data.tool, data.input)
      if (!mapped || (before && data.tool === "read") || (!before && data.status !== "completed")) return
      const [tool_name, tool_input] = mapped
      const root = await rootOf(ctx, data.sessionID)
      if (!root || !(tool_input.file_path || tool_input.command)) {
        if (before) throw new Error("AgentDocker could not identify the session or file for this edit.")
        return
      }
      register(root)
      const answer = send(root, before ? "PreToolUse" : "PostToolUse", {
        tool_name, tool_input, agent_id: data.sessionID === root ? undefined : data.sessionID,
      })
      const decision = answer?.hookSpecificOutput
      if (before && decision?.permissionDecision === "deny") {
        throw new Error(decision.permissionDecisionReason)
      }
    }
    await attach(ctx.tool, "execute.before", data => toolCall(data, true))
    await attach(ctx.tool, "execute.after", data => toolCall(data, false))

    // Step events carry a resolved model and assistant message id. Ignore
    // metadata requests and steps for other sessions sharing this server.
    let events
    let closed = false
    async function consume() {
      events = ctx.event.subscribe()[Symbol.asyncIterator]()
      while (!closed) {
        const { value: event, done } = await events.next()
        if (closed) return
        if (done) break
        const id = event.data?.sessionID
        const session = sessions.get(id)
        if (!session) continue
        switch (event.type) {
          case "session.step.started": {
            const model = label(event.data.model)
            const model_turn = event.data.assistantMessageID
            if (model && typeof model_turn === "string") send(id, "ModelReport", { model, model_turn })
            break
          }
          case "session.execution.succeeded":
          case "session.execution.interrupted":
          case "session.execution.failed": {
            const unfinished = event.type !== "session.execution.succeeded"
            // Only acknowledge memory that made it into a completed turn.
            // This plug-in never drains or acknowledges inbox messages.
            if (!unfinished && session.told?.length) send(id, "Delivered", { told: session.told })
            session.told = session.prompt = undefined
            send(id, "Stop", { stop_hook_active: true, unfinished })
            break
          }
          case "session.deleted":
            sessions.delete(id)
            send(id, "SessionEnd")
            break
        }
      }
    }
    void consume().catch(() => {
      if (!closed) missing.push("event.subscribe")
    })
    return () => {
      closed = true
      void events?.return?.()
      for (const id of sessions.keys()) send(id, "SessionEnd")
      sessions.clear()
    }
  },
}
