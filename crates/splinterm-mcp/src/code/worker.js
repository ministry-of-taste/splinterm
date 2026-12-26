// The user function is compiled separately. It has no lexical access to the
// pipe. This is a convenience API. The parent validates every message.
(async (source, pipe) => {
  "use strict"
  const {parse, stringify} = JSON
  const AsyncFunction = (async () => {}).constructor
  let next = 0
  class SplintermError extends Error {
    constructor(id, error) {
      super(error.message)
      this.name = "SplintermError"
      this.id = id
      this.code = error.code
      this.retryable = error.retryable
      this.next = error.next
    }
  }
  function call(op, args = {}) {
    const id = ++next
    const reply = parse(pipe(stringify({kind: "call", id, op, args})))
    if (reply.id !== id) throw new Error()
    if (reply.error) throw new SplintermError(id, reply.error)
    return reply.value
  }
  const sp = {
    async sleep(ms) { call("sleep", {ms}) },
    log(...values) {
      const text = values.map(v => typeof v === "string" ? v : stringify(v)).join(" ")
      call("log", {text})
    }
  }
  let run
  try {
    run = new AsyncFunction("sp", "SplintermError", '"use strict";\n' + source)
  } catch {
    return stringify({kind: "fault", fault: "syntax"})
  }
  try {
    const value = await run(sp, SplintermError)
    return stringify({kind: "done", result: value ?? null})
  } catch (error) {
    if (error instanceof SplintermError) return stringify({kind: "uncaught", id: error.id})
    return stringify({kind: "fault", fault: "exception"})
  }
})
