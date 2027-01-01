// Replay the OpenCode server trace against the exact module setup installs.
const assert = require("node:assert/strict")
const fs = require("node:fs")
const path = require("node:path")
const test = require("node:test")
const vm = require("node:vm")
const trace = require("./opencode_trace.cjs")

const source = fs.readFileSync(path.join(__dirname, "../crates/cli/opencode/agentdocker.js"), "utf8")
  .replace('import { spawnSync } from "node:child_process"', "")
  .replace("export default", "globalThis.plugin =")

async function run({ version, missing, pre, parents = {} } = {}) {
  const calls = []
  const warnings = []
  const sandbox = {
    console: { warn: s => warnings.push(s) },
    spawnSync(exe, args, options) {
      assert.equal(exe, "__AGENTDOCKER__")
      assert.equal(args.join(" "), "hook opencode")
      const event = JSON.parse(options.input)
      calls.push(event)
      if (event.hook_event_name === "PreToolUse" && pre) return pre
      if (event.hook_event_name !== "SessionStart") return { status: 0 }
      return {
        status: 0,
        stdout: JSON.stringify({
          agentdocker: { agent: "fixture", told: [{ agent: "fixture" }] },
          hookSpecificOutput: { additionalContext: "orientation for " + event.session_id },
        }),
      }
    },
  }
  vm.runInNewContext(source, sandbox)
  const hooks = await trace(sandbox.plugin, "/project", parents, version, missing)
  return { ...hooks, calls, warnings, of: kind => calls.filter(e => e.hook_event_name === kind) }
}

const edit = { tool: "write", sessionID: "root", input: { path: "note.txt" } }

test("newer v2 keeps working without writing to the server console", async () => {
  const h = await run({ version: "2.9.1" })
  assert.equal((await h.prompt("root"))[0].text, "orientation for root")
  await h.step("root")
  await h.tool["execute.before"](edit)
  await h.prompt("root")
  assert.deepEqual(h.warnings, [])
  assert.equal(h.of("ModelReport")[0].model, "local/tiny:latest")
  assert.equal(h.of("PreToolUse")[0].tool_input.file_path, "note.txt")
  h.dispose()
  assert.ok(h.cancelled())
  assert.equal(h.of("SessionEnd").length, 1)
})

test("other majors and missing parent lookup never guess a root", async () => {
  for (const h of [await run({ version: "1.5.0" }), await run({ version: "3.0.0" }),
                    await run({ missing: ["session.get"] })]) {
    assert.equal(h.session.prompt, undefined)
    assert.equal(h.tool["execute.before"], undefined)
    assert.equal(h.calls.length, 0)
  }
})

test("child edits belong to their actual root, even before its prompt", async () => {
  const h = await run({ parents: { child: "parent", parent: "root", loop: "loop" } })
  await h.prompt("other")
  await h.tool["execute.before"]({ ...edit, sessionID: "child" })
  const [request] = h.of("PreToolUse")
  assert.equal(request.session_id, "root")
  assert.equal(request.agent_id, "child")
  await h.prompt("child")
  await h.step("child")
  assert.equal(h.of("ModelReport").length, 0)
  for (const sessionID of ["loop", "elsewhere"]) {
    await assert.rejects(h.tool["execute.before"]({ ...edit, sessionID }), /could not identify/)
  }
  assert.deepEqual(h.of("SessionStart").map(e => e.session_id), ["other", "root"])
  assert.equal((await h.context("other"))[0].text, "orientation for other")
  await h.event("session.deleted", { sessionID: "other" })
  h.dispose()
  assert.deepEqual(h.of("SessionEnd").map(e => e.session_id), ["other", "root"])
})

test("conflict and timeout refuse edits, an unreachable daemon permits them", async () => {
  for (const reason of ["held by fixture-peer", "daemon is starting or busy"]) {
    const pre = { status: 0, stdout: JSON.stringify({
      hookSpecificOutput: { permissionDecision: "deny", permissionDecisionReason: reason },
    }) }
    const h = await run({ pre })
    await assert.rejects(h.tool["execute.before"](edit), new RegExp(reason))
    h.dispose()
  }
  const slow = await run({ pre: { error: { code: "ETIMEDOUT" }, status: null } })
  await assert.rejects(slow.tool["execute.before"](edit), /Try again/)
  slow.dispose()
  for (const pre of [{ status: 0, stdout: "" }, { status: 1, error: { code: "ENOENT" } }]) {
    const h = await run({ pre })
    await h.tool["execute.before"](edit)
    h.dispose()
  }
})

test("only successful tool operations refresh observations", async () => {
  const h = await run()
  const after = h.tool["execute.after"]
  await after({ ...edit, status: "failed" })
  await after({ ...edit, tool: "read", status: "completed" })
  await after({ ...edit, status: "completed" })
  assert.deepEqual(h.of("PostToolUse").map(e => e.tool_name), ["Read", "Write"])
  h.dispose()
})

test("patch maps OpenCode paths to the lease matcher without changing the input", async () => {
  const h = await run()
  const patchText = "*** Begin Patch\n*** Update File:  one.txt  \n*** Move to: two.txt  \n@@\n-old\n+new\n*** End Patch"
  const call = { sessionID: "root", tool: "patch", input: { patchText } }
  await h.tool["execute.before"](call)
  await h.tool["execute.after"]({ ...call, status: "completed" })
  for (const name of ["PreToolUse", "PostToolUse"]) {
    const [event] = h.of(name)
    assert.equal(event.tool_name, "apply_patch")
    assert.equal(event.tool_input.command, "*** Begin Patch\n*** Update File: one.txt\n*** Move to: two.txt\n@@\n-old\n+new\n*** End Patch")
  }
  assert.equal(call.input.patchText, patchText)
  h.dispose()
})

test("header-like update context stays content, even after a move", async () => {
  const h = await run()
  const patchText = [
    "*** Begin Patch", "  *** Add File:  first  ", "+text", "  *** Update File:  guide  ",
    "*** Move to:  new-guide  ", "@@", " *** Delete File: untouched", "-old", "+new",
    "*** Add File:  last  ", "+text", "*** End Patch",
  ].join("\n")
  await h.tool["execute.before"]({ sessionID: "root", tool: "patch", input: { patchText } })
  const headers = h.of("PreToolUse")[0].tool_input.command.split("\n").filter(line => line.startsWith("*** "))
  assert.deepEqual(headers, [
    "*** Begin Patch", "*** Add File: first", "*** Update File: guide",
    "*** Move to: new-guide", "*** Add File: last", "*** End Patch",
  ])
  h.dispose()
})

test("only root assistant steps report model names, never settings or URLs", async () => {
  const h = await run()
  await h.prompt("root")
  await h.step("other")
  for (const id of ["https://invalid.example", "bad\nmodel", "a".repeat(80)]) await h.step("root", id)
  await h.event("session.step.started", {
    sessionID: "root", assistantMessageID: "msg_a", model: { providerID: "llama.cpp", id: "org/model:4b", settings: "private" },
  })
  const reports = h.of("ModelReport")
  assert.equal(reports.length, 1)
  assert.equal(reports[0].model, "llama.cpp/org/model:4b")
  assert.ok(!JSON.stringify(reports).includes("private"))
  h.dispose()
})

test("no inbox acknowledgement or wake, memory acknowledged only after success", async () => {
  const h = await run()
  for (const type of ["interrupted", "failed", "succeeded"]) {
    await h.prompt("root")
    await h.step("root")
    await h.event("session.execution." + type, { sessionID: "root" })
    assert.equal(h.of("Delivered").length, type === "succeeded" ? 1 : 0)
  }
  assert.ok(h.of("Stop").every(e => e.stop_hook_active))
  assert.equal(h.of("Delivered")[0].delivered, undefined)
  assert.deepEqual(h.of("Delivered")[0].told, [{ agent: "fixture" }])
  h.dispose()
})

test("one missing surface does not turn off the others", async () => {
  const noTool = await run({ missing: ["tool.hook"] })
  await noTool.prompt("root")
  await noTool.step("root")
  assert.equal(noTool.of("ModelReport").length, 1)
  assert.deepEqual(noTool.calls[0].opencode_missing, ["execute.before", "execute.after"])
  noTool.dispose()

  const noEvents = await run({ missing: ["event.subscribe"] })
  await noEvents.prompt("root")
  await noEvents.tool["execute.before"](edit)
  assert.deepEqual(noEvents.calls[0].opencode_missing, ["event.subscribe"])
  assert.equal(noEvents.of("PreToolUse").length, 1)
  assert.equal(noEvents.of("ModelReport").length, 0)
  assert.equal(noEvents.of("Stop").length, 0)
  noEvents.dispose()

  const noSessionHook = await run({ missing: ["session.hook"] })
  await noSessionHook.tool["execute.before"](edit)
  assert.deepEqual(noSessionHook.calls[0].opencode_missing, ["prompt", "context"])
  assert.equal(noSessionHook.of("SessionStart")[0].session_id, "root")
  noSessionHook.dispose()
})
