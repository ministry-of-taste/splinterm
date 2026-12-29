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
      floating: s.floating,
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
    const {title, text, rows, matches, cwd, progress, continuation_cursor, resync_required} = data
    return {
      title, text, rows, matches, cwd, progress,
      cursor: continuation_cursor ?? undefined, resyncRequired: resync_required
    }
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
        mode:o.mode, max_matches:o.max, cursor:o.cursor}))
    },
    async jumpPrompt(s, direction, o = {}) {
      const {data} = call("jumpPrompt", {...ref(s), direction, from_row_id:o.fromRowId})
      return {rowId:data.row_id}
    },
    async lastCommandOutput(s, o = {}) {
      const {span} = call("lastCommandOutput", {...ref(s), prompt_row_id:o.promptRowId}).data
      return span && {
        startRowId:span.start_row_id, endRowId:span.end_row_id, rowCount:span.row_count,
        exitCode:span.exit_code, finished:span.finished, truncated:span.truncated
      }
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
  function launched({data, resource}) {
    return {
      id: data.splint_id ?? resource.splint_id,
      incarnation: data.incarnation ?? resource.incarnation,
      lair: resource.lair_id, dojo: data.dojo_id ?? resource.dojo_id
    }
  }
  function restored({data}) {
    return {restored:data.restored_count, failed:data.failed_count, partial:data.partial}
  }
  function launch(o) { return {argv:o.argv, cwd:o.cwd} }
  function control(s, handle) {
    const binding = {...s, controller_handle: handle}
    function input(text, keys) {
      call("input", {...binding, text, keys:keys.length ? keys : undefined})
    }
    function decide(t, decision) {
      call("decide", {controller_handle:handle, transfer_handle:t?.id, decision})
    }
    return {
      async send(text, ...keys) { input(text, keys) },
      async type(text) { input(text, []) },
      async press(...keys) { input(undefined, keys) },
      async resize(columns, rows) { call("resize", {...binding, columns, rows}) },
      async transfers() { return call("transfers", {controller_handle:handle}) },
      async accept(t) { decide(t, "accept") },
      async deny(t) { decide(t, "deny") }
    }
  }
  const actions = {
    async withControl(s, fn, o = {}) {
      if (typeof fn !== "function") throw new TypeError()
      const pane = ref(s)
      const transfer = o.transfer === true
      const takeover = transfer && o.takeover === false ? undefined : o.takeover
      const handle = call(transfer ? "transfer" : "acquire",
        {...pane, modes:o.modes ?? ["input","resize"], takeover})
      let completed = false
      try {
        const result = await fn(control(pane, handle))
        completed = true
        return result
      } finally {
        // Preserve a failed operation if the connection also died on release.
        try { call("release", {controller_handle:handle}) }
        catch (e) { if (completed) throw e }
      }
    },
    async requestAccess(lair, access = "look") {
      const request = typeof access === "string" ? {level:access} :
        {scopes:access?.scopes, cancel_request_id:access?.cancelRequestId}
      const {data} = call("requestAccess", {lair_id:lair,...request})
      return {
        status:data.status ?? "granted", requestId:data.pending_request_id,
        grantId:data.grant_id, scopes:data.granted_scopes,
        expiresAt:data.expires_at, source:data.source
      }
    },
    async createLair(o = {}) {
      return launched(call("createLair", {...launch(o), name:o.name}))
    },
    async newDojo(lair, o = {}) {
      return launched(call("newDojo", {...launch(o), lair_id:lair, name:o.name}))
    },
    async split(s, o = {}) {
      return launched(call("split", {...ref(s), ...launch(o), axis:o.axis ?? "horizontal",
        side:o.side ?? "after", ratio:o.ratio ?? 0.5}))
    },
    async relaunch(s, argv, o = {}) {
      return launched(call("relaunch", {...ref(s), argv, cwd:o.cwd}))
    },
    async restore(s) { return launched(call("restore", ref(s))) },
    async restoreDojo(dojo) { return restored(call("restoreDojo", {dojo_id:dojo})) },
    async restoreLair(lair) { return restored(call("restoreLair", {lair_id:lair})) },
    async rename(s, name) {
      call("rename", {...ref(s), ...(name === null ? {use_app_name:true} : {title:name})})
    },
    async renameDojo(dojo, name) { call("renameDojo", {dojo_id:dojo, name}) },
    async renameLair(lair, name) { call("renameLair", {lair_id:lair, name}) },
    async setRatio(s, ratio) { call("setRatio", {...ref(s), ratio}) },
    async setDefaultFocus(s) { call("setDefaultFocus", {...ref(s), dojo_id:s?.dojo}) },
    async swapSplints(a, b) {
      call("swapSplints", {
        first_splint_id:a?.id, first_incarnation:a?.incarnation,
        second_splint_id:b?.id, second_incarnation:b?.incarnation
      })
    },
    async rotateDojo(dojo, direction = "forward") { call("rotateDojo", {dojo_id:dojo, direction}) },
    async transposeSplit(s) { call("transposeSplit", ref(s)) },
    async equalizeDojo(dojo) { call("equalizeDojo", {dojo_id:dojo}) },
    async breakSplintToDojo(s, o = {}) {
      return launched(call("breakSplintToDojo", {...ref(s), name:o.name}))
    },
    async joinSplintIntoDojo(source, target, o = {}) {
      return launched(call("joinSplintIntoDojo", {
        source_splint_id:source?.id, source_incarnation:source?.incarnation,
        target_splint_id:target?.id, target_incarnation:target?.incarnation,
        axis:o.axis ?? "horizontal", side:o.side ?? "after", ratio:o.ratio ?? 0.5
      }))
    },
    async addFloatingSplint(dojo, o = {}) {
      const reply = call("addFloatingSplint", {
        ...launch(o), dojo_id:dojo, visible:o.visible, rect:o.rect, title:o.title
      })
      return {...launched(reply), floating:reply.data.floating}
    },
    async toggleFloatingSplint(s) {
      return {visible:call("toggleFloatingSplint", ref(s)).data.visible}
    },
    async setFloatingSplintRect(s, rect) { call("setFloatingSplintRect", {...ref(s), rect}) },
    async status(state, o = {}) {
      // Only omission means the enclosing pane. Preserve malformed explicit
      // targets across JSON serialization for the parent's schema check.
      const s = o.splint
      const target = "splint" in o ? {splint_id:s?.id ?? null, incarnation:s?.incarnation ?? null} : {}
      call("status", {...target, state, detail:o.detail, ttl_seconds:o.ttlSeconds})
    },
    async kill(s, o) { call("kill", {...ref(s), confirm:o?.confirm}) },
    async close(s, o) { call("close", {...ref(s), confirm:o?.confirm}) },
    async closeDojo(dojo, o) { call("closeDojo", {dojo_id:dojo, confirm:o?.confirm}) },
    async closeFloatingSplint(s, o) { call("closeFloatingSplint", {...ref(s), confirm:o?.confirm}) },
    async revoke(grantId, o) { call("revoke", {grant_id:grantId, confirm:o?.confirm}) },
    admin: {
      async authorizationStatus(s) {
        const {data} = call("authorizationStatus", ref(s))
        return {authorized:data.authorized, scopes:data.scopes, policyGeneration:data.policy_generation}
      },
      async audit(o = {}) {
        const {data} = call("audit", {cursor:o.cursor, max_records:o.maxRecords})
        return {retention:data.retention, retentionGap:data.retention_gap,
          records:data.records.map(r => ({id:r.audit_id, operation:r.operation, outcome:r.outcome})),
          cursor:data.continuation_cursor ?? undefined}
      }
    }
  }
  const sp = {
    ...reads, ...actions,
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
