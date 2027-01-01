// Synthetic OpenCode 2.7.0 server events. The hook arguments and ordering
// follow a local run. No provider, network listener or real identifiers.
module.exports = async function trace(plugin, directory, parents = {}, version = "2.7.0", omit = []) {
  const session = Object.create(null)
  const tool = Object.create(null)
  let deliver
  let cancelled = false
  const events = {
    [Symbol.asyncIterator]() { return this },
    next() { return new Promise(resolve => { deliver = resolve }) },
    return() {
      cancelled = true
      deliver({ done: true })
      return Promise.resolve({ done: true })
    },
  }
  const ctx = {
    app: { version },
    location: { directory },
    session: {
      async get({ sessionID }) {
        return {
          id: sessionID,
          parentID: parents[sessionID],
          location: { directory: sessionID === "elsewhere" ? directory + "/other" : directory },
        }
      },
      hook(name, run) { session[name] = run },
    },
    tool: { hook(name, run) { tool[name] = run } },
    event: { subscribe: () => events },
  }
  for (const surface of omit) {
    const [owner, method] = surface.split(".")
    delete ctx[owner][method]
  }
  const dispose = await plugin.setup(ctx)
  async function event(type, data) {
    if (!deliver || cancelled) throw new Error("no event consumer")
    const next = deliver
    deliver = undefined
    next({ value: { type, data }, done: false })
    await new Promise(resolve => setImmediate(resolve))
  }
  async function context(sessionID) {
    const system = []
    await session.context({ sessionID, system })
    return system
  }
  async function prompt(sessionID, text = "read the file") {
    await session.prompt({ sessionID, prompt: { text } })
    return context(sessionID)
  }
  function step(sessionID, id = "tiny:latest", assistantMessageID = "msg_first") {
    return event("session.step.started", {
      sessionID, assistantMessageID, model: { providerID: "local", id },
    })
  }
  return { session, tool, event, context, prompt, step, dispose, cancelled: () => cancelled }
}
