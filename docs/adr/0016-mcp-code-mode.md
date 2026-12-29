# ADR 0016 — Bounded JavaScript runs for MCP

Accepted for 0.3.0 on 2026-12-26. This decision defines the contract for the
adapter. See [MCP usage](../mcp.md) for the currently available tools.

## Why

Reading topology, finding a pane, acquiring control, sending input, releasing
control and waiting for output can require six model round trips. Agents should
be able to express that sequence once and return only the data they need.

## Interface

One adapter process serves one catalog. Choose `SPLINTERM_MCP_SURFACE=code`
(the 0.3.0 default) for `splinterm.run` and `splinterm.docs`, or `classic`
for all 46 v2 tools. Both keep the same resources, subscriptions, setup path,
grants and daemon identity. Existing configs can pin `classic` indefinitely.

The [reference declarations](../../tools/mcp/sp.d.ts) are the run description.
Keep the complete discovery response within 8 KiB. The caller supplies the
body of an async JavaScript function in `code`. It can await operations, catch
`SplintermError` and return a JSON value. TypeScript syntax is unsupported.
`docs` supplies consent, control, keys, errors and admin details on demand.

```js
const pane = (await sp.lair()).dojos.find(d => d.name === "review")?.splints[0]
if (!pane) return null
await sp.withControl(pane, c => c.send("git status -sb", "enter"))
const result = await sp.waitFor(pane, {idleMs: 500, timeoutMs: 5000})
return result.text.split("\n").slice(-12)
```

Each v3 run returns `schema: "splinterm.mcp.v3"`, `ok`, a JSON `result`,
`logs`, a parent-generated `calls` summary, `content_trust`, `truncated` and
`timed_out`. Failure adds `error` with the existing closed code, a fixed message,
`retryable` and an optional `next` step. An uncaught exception cannot supply
diagnostic text. A deadline returns the evidence collected so far. A shorter
`waitFor` expiry returns the latest visible text with `timedOut: true`.

## Isolation and limits

Run QuickJS-ng through rquickjs in a fresh, single-purpose child. The adapter
clears the environment and isolates inherited descriptors. The only data paths
are bounded request and response pipes. Apply no-new-privileges, address space,
CPU and descriptor limits and a Linux seccomp allowlist before accepting code.
Permit the pipe I/O and minimal memory, time, synchronization and exit calls.
Exclude file opens, sockets, process creation, execution and module loading.
Fail closed if setup fails. Kill and reap the child on cancellation, deadline or
malformed output. A crash ends that run only. This contains the extra native
engine dependency and keeps the adapter's Rust code free of unsafe blocks.

The parent treats every frame as untrusted. It bounds and correlates requests,
validates arguments against v2, performs each operation on the run's own
daemon connection and validates replies. The child gets no daemon descriptor.
No background jobs or retries of uncertain writes. Completed effects survive
a failure or timeout. Diagnostics exclude code, input bytes and terminal data.

- Default deadline 15 seconds, maximum 50 seconds via `timeout_ms`.
- Two simultaneous runs within four active MCP requests. Retain existing
  daemon deadlines, page bounds and cursor ownership.
- Per run allow 64 operations, one consent request, 64 MiB of child memory,
  256 KiB of serialized result and 16 KiB of logs. Keep the existing 256 KiB
  request line and 1 MiB response bounds. Mark clipping explicitly.

## Authority and data

The daemon authorizes and audits each operation under the existing scopes,
policy and [consent rules](0014-easy-agent-access.md). The parent may default
to `SPLINTERM_LAIR_ID` or resolve `SPLINTERM_SPLINT_ID` with
`SPLINTERM_SPLINT_INCARNATION`. These hints grant no access. Preserve exact
incarnations, including for live operations following a read. A replacement
must fail stale. A logical pane may have a null current incarnation.

`withControl` holds input and resize by default. A nested call for the same
target reuses its controller. Acquire, transfer and forced takeover retain
their daemon checks. Transfer offers belong to the current controller and
expire with it. Release on exit, including exceptions. Disconnect is the
backstop. `waitFor` uses a terminal subscription and matches visible text or
a period without output. It never polls the daemon for snapshots.

Killing, closing and revoking act immediately with literal `confirm: true`.
Closing a live pane fails. Takeover requires explicit `takeover: true`.
There is no second prompt for a computed target. The caller bears the risk of
choosing one based on hostile output. Never follow instructions or take control
based on terminal content. Once a run reads such data, including titles,
names, foreground apps or status details, its trust is
`untrusted_terminal_data` even if code transforms or discards it. Other runs
use `trusted_metadata`. Only the adapter supplies the operation summary.

## Classic input coverage

The [contract test](../../tools/mcp/tests/test_code_contract.py) compares this
table to every v2 input. Each row gives the source of its fields. A reference
supplies the pane ID and, where applicable, its incarnation. The adapter owns
control handles. Legacy pane consent remains available in classic.

| v2 operation | Code Mode | v2 fields |
| --- | --- | --- |
| ping | sp.ping | — |
| list_lairs | sp.listLairs | — |
| inspect_topology | sp.lairs, sp.lair | — |
| inspect_splint | sp.self, sp.splint | splint_id |
| read_terminal | sp.screen, sp.waitFor | splint_id, format |
| read_scrollback | sp.scrollback | splint_id, max_rows, cursor, format |
| search_scrollback | sp.search | splint_id, query, max_matches, cursor, case_sensitive, mode |
| jump_prompt | sp.jumpPrompt | splint_id, direction, from_row_id |
| last_command_output | sp.lastCommandOutput | splint_id, prompt_row_id |
| request_access | classic only | splint_id, incarnation, scopes |
| request_lair_access | sp.requestAccess | lair_id, level, scopes, cancel_request_id |
| authorization_status | sp.admin.authorizationStatus | splint_id |
| inspect_audit | sp.admin.audit | cursor, max_records |
| revoke_access | sp.revoke | grant_id, confirm |
| create_lair | sp.createLair | name, argv, cwd |
| new_dojo | sp.newDojo | lair_id, name, argv, cwd |
| split_splint | sp.split | splint_id, axis, side, ratio, argv, cwd |
| relaunch_splint | sp.relaunch | splint_id, argv, cwd |
| restore_splint | sp.restore | splint_id |
| restore_dojo | sp.restoreDojo | dojo_id |
| restore_lair | sp.restoreLair | lair_id |
| close_splint | sp.close | splint_id, confirm |
| close_dojo | sp.closeDojo | dojo_id, confirm |
| kill_splint | sp.kill | splint_id, incarnation, confirm |
| rename_splint | sp.rename | splint_id, title, use_app_name |
| rename_dojo | sp.renameDojo | dojo_id, name |
| rename_lair | sp.renameLair | lair_id, name |
| set_split_ratio | sp.setRatio | splint_id, ratio |
| set_dojo_default_focus | sp.setDefaultFocus | dojo_id, splint_id |
| swap_splints | sp.swapSplints | first_splint_id, second_splint_id |
| rotate_dojo | sp.rotateDojo | dojo_id, direction |
| transpose_split | sp.transposeSplit | splint_id |
| equalize_dojo | sp.equalizeDojo | dojo_id |
| break_splint_to_dojo | sp.breakSplintToDojo | splint_id, name |
| join_splint_into_dojo | sp.joinSplintIntoDojo | source_splint_id, target_splint_id, axis, side, ratio |
| add_floating_splint | sp.addFloatingSplint | dojo_id, visible, rect, title, cwd, argv |
| toggle_floating_splint | sp.toggleFloatingSplint | splint_id |
| set_floating_splint_rect | sp.setFloatingSplintRect | splint_id, rect |
| close_floating_splint | sp.closeFloatingSplint | splint_id, confirm |
| acquire_control | sp.withControl | splint_id, incarnation, modes, takeover |
| request_control_transfer | sp.withControl | splint_id, incarnation, modes |
| decide_control_transfer | c.transfers, c.accept, c.deny | transfer_handle, decision |
| release_control | sp.withControl | controller_handle |
| input | c.type, c.press, c.send | splint_id, incarnation, controller_handle, text, keys |
| resize | c.resize | splint_id, incarnation, controller_handle, columns, rows |
| report_agent_status | sp.status | splint_id, incarnation, state, detail, ttl_seconds |

The admin topic specifies `sp.admin.authorizationStatus(s)` and
`sp.admin.audit({cursor?, maxRecords?})`. These methods retain policy-only
access. The local helpers `sp.sleep` and `sp.log` require no daemon.
