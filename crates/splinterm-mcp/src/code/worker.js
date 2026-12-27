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
  function ref(s) {
    return {splint_id: s?.id, incarnation: s?.incarnation}
  }
  function pane(s, lair, dojo) {
    const a = s.agent_status
    return {
      id: s.splint_id, incarnation: s.current_incarnation ?? s.last_incarnation,
      lair, dojo, title: s.title, state: s.state, foregroundApp: s.foreground_app,
      agentStatus: a && {
        state: a.state, detail: a.detail, stale: a.stale,
        reportedAgeMs: a.reported_age_ms, sequence: a.sequence
      }
    }
  }
  function inspected(value) {
    if (!value) return null
    const r = value.resource
    return pane({...value.data, ...r}, r.lair_id, r.dojo_id)
  }
  function tree(value) {
    return value.data.lairs.map(l => ({
      id: l.lair_id, name: l.name, revision: value.resource.topology_revision,
      dojos: l.dojos.map(d => ({
        id: d.dojo_id, name: d.name, defaultFocus: d.default_focus_splint_id,
        splints: d.splints.map(s => pane(s, l.lair_id, d.dojo_id))
      }))
    }))
  }
  function page({data}) {
    const {title, text, rows, matches, continuation_cursor, resync_required} = data
    return {title, text, rows, matches, cursor: continuation_cursor ?? undefined, resyncRequired: resync_required}
  }
  const reads = {
    async ping() { return call("ping").data.protocol_version },
    async self() { return inspected(call("self")) },
    async listLairs() {
      return call("listLairs").data.lairs.map(l => ({id:l.lair_id, name:l.name}))
    },
    async lairs() { return tree(call("lairs")) },
    async lair(id) { return tree(call("lair", {lair_id:id}))[0] },
    async splint(s) {
      return inspected(call("splint", typeof s === "string" ? {splint_id:s} : ref(s)))
    },
    async screen(s, o = {}) {
      return page(call("screen", {...ref(s), format:o.cells ? "cells" : "text"}))
    },
    async scrollback(s, o = {}) {
      return page(call("scrollback", {...ref(s), format:o.cells ? "cells" : "text",
        max_rows:o.rows, cursor:o.cursor}))
    },
    async search(s, query, o = {}) {
      return page(call("search", {...ref(s), query, case_sensitive:o.caseSensitive,
        max_matches:o.max, cursor:o.cursor}))
    },
    async waitFor(s, {text, idleMs, timeoutMs} = {}) {
      const pattern = text instanceof RegExp
      const matching = pattern || typeof text === "string"
      let frame = call("waitFor", {...ref(s), matching, idle_ms:idleMs, timeout_ms:timeoutMs})
      try {
        while (!frame.finished) {
          if (pattern) text.lastIndex = 0
          if (matching && (pattern ? text.test(frame.text) : frame.text.includes(text))) break
          frame = call("waitNext")
        }
        return {text:frame.text, timedOut:frame.timedOut}
      } finally {
        call("waitEnd")
      }
    }
  }
  const sp = {
    ...reads,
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
