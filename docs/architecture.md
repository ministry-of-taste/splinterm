# Architecture

[ADR 0001](adr/0001-foot-rust-port.md) establishes Foot as the authoritative
implementation and behavioral foundation for Splinterm's Rust terminal port.
The boundaries below reorganize ownership for persistence; they do not replace
Foot with another terminal engine.

Splinterm has two lifetimes: the graphical client may come and go, while the
daemon owns terminal processes and session state. A third-party automation
client, including a coding agent or MCP adapter, is also disposable and receives
no authority from running inside a Splint.

```text
local native splinterm (one Window may hold mixed local + remote tabs, keyed by WindowTabKey)
  ├─ EndpointId::Local ────────────────────→ owner-only splinterd Unix socket (TrustedUi)
  └─ EndpointId::Remote(<profile>) ────────→ isolated EndpointSlot per profile
       └─ one supervised OpenSSH child (SPGR v1..=v2, keepalive, non-interactive reconnect)
            └─ splinterm relay --graphical-stdio
                 ├─ bounded logical channels → remote splinterd Unix connections (RemoteInteractive)
                 └─ bounded OpenImageChannel (SPGR v2, BinaryChunks-only, max 4 concurrent)

splinterd → Topology → Lairs → Dojos → Tiled LayoutNode tree + bounded FloatingSplints (max 8/Dojo)
```

## Crate boundaries

### `splinterm-core`

Transport- and UI-independent state. A `Topology` catalogs named persistent
`Lair` sessions. Each `Lair` owns zero or more `Dojo` layouts, and each `Dojo`
owns a binary layout tree whose leaves are tiled `Splint` terminal surfaces plus
at most 8 optional z-ordered floating scratchpad `Splint`s (`FloatingRect`
normalized in thousandths). `splinterm-core` also owns pure layout surgery
(`swap`, `rotate`, `transpose`, `equalize`, `break`, and `join`).

This crate must not depend on Wayland, async runtimes, PTYs, or a wire format.

### `splinterm-protocol`

Request/response types shared by both processes. The current development
protocol uses bounded length-prefixed JSON frames, version-range negotiation
(`51..=52`, `MIN_COMPATIBLE_PROTOCOL_VERSION..=PROTOCOL_VERSION`),
request IDs, peer-UID verification, stable errors, and explicit subscription
resynchronization. Protocol v27 carries closed access scopes, grant status,
revocation events, bounded direct command argv/working-directory/shell launch
fields, semantic terminal updates, topology and history generations, stable row
IDs, revision-bound scrollback/search pages, visible-row identity, and bounded
per-Splint control-status/transfer events. Command arguments
are never rebuilt as a shell string. Protocol DTOs remain separate from
terminal and daemon runtime structs.

Private protocol 52 negotiates `51..=52` (keeping `v51` wire compatibility for
older clients) and adds layout-surgery and floating-Splint requests/preflights,
`SearchMode::{Literal, Regex}` on scrollback search, additive OSC 133 semantic
prompt marks/jumps/output-span queries (`JumpPrompt`, `LastCommandOutput`,
`SubscriptionEvent::SemanticPrompt`), OSC 7 untrusted CWD hints, OSC 8 bounded
hyperlinks, OSC 9;4 progress, bounded rate-limited display-only
`SubscriptionEvent::TerminalNotification`, `WindowResumeRecord` v2 for mixed
local+remote Windows, role-scoped `MAX_POOLED_SUBSCRIPTIONS = 256` for
`TrustedUi`/`RemoteInteractive` (leaving `Automation` at `4`), and
`BinaryChunks`-only remote image transfer for verified outside-every-Splint
`RemoteInteractive` connections.

A connection negotiated at version 51 receives tiled topology and matching
runtime metadata at the daemon's original revision. A layout change uses a
generic snapshot refresh when its event kind requires 52. The writer omits
OSC metadata and skips new semantic events before allocating sequence numbers.
Clients reject unsupported operations, including regex searches, before sending
them. Version 52 adds `Attach.omit_images` for text-only observation. The client
also discards image metadata from older peers when images are disabled.

Private protocol 51 reports the `all_workspaces` policy selector in the
access inventory. The daemon checks the protected system adapter at
connection time and evaluates the selector against live resources. See the
[host opt-in](mcp.md#all-workspaces-on-a-trusted-host).

Private protocol 50 lets a client bind a prepared single-Splint mutation
to a process incarnation. Relaunch and restore can change that identity
without advancing the topology revision. The daemon checks the guard under
the same lock it holds through launch resolution and commit. Code Mode
supplies this guard for explicit Splint references. Older daemons fail the
version handshake before they can ignore the guard.

### `splinterd`

Owns the authoritative Topology and all PTY file descriptors, child
processes, scrollback, and durable snapshots. Clients should be disposable
without ending sessions. The daemon must not depend on Wayland and should run
on headless Linux hosts such as `neuromancer`.

For ungranted terminal access, the daemon launches a disposable sibling
`splinterm consent` process over a private inherited Unix socket. Random
one-use capability material and the bounded grant-once/deny exchange stay on
that channel. In-memory grants bind peer UID/PID/executable identity,
Splint/incarnation, and explicit scopes. Revocation releases tied controllers
and subscriptions; bounded audit metadata excludes terminal, clipboard, and
input bodies. Per-Splint controller leases bind daemon-owned connection IDs.
Control observers receive subscriber-specific status without peer identity;
transfer requests are bounded, owner-decided, timeout-denied, and cancelled on
either disconnect, release of the owner's lease, or its replacement.
Forced transfer uses a separate trusted consent prompt,
"Just this once" only: the daemon's own dialog for the installed client, and
for a remote Window, whose relay must run outside every Splint, an offer to
that Window's own consent responder alone (ADR 0015), failing at once without
one and never falling back to this host's display.
A Window that is not a pane's controller takes it when a person resizes the pane
(`ReclaimControl`): no prompt, from any holder, an agent included. The Window
sends it only for a debounced toplevel configure that changed its size while it
had keyboard focus and kept it through the debounce, at least a second after the
Window first mapped, never for its own layout, font, scale, or resume resizes. A
stale lease the daemon then refuses makes the losing pane a viewer; it never
ends the pane. The daemon accepts it only from the installed client and from
remote Windows' relays running outside every Splint, and no policy grants it;
the connection that lost the lease is told a Window took it, not which. ADR 0007
and ADR 0010 list the residual risks.
A program's OSC 52 clipboard set or query leaves its terminal actor as a
bounded daemon event, never as terminal output or update history, and reaches
only the control subscription of the Window connection, installed client or
remote Window whose relay runs outside every Splint, that holds the pane's
controller lease. A shared Window queue ties each request to the source
endpoint, pane, incarnation and controller lease. The Window checks the active source
and the local or remote policy again when a delayed read completes. A query
nobody answers within two seconds gets the empty reply. The actor writes
replies in the order the program asked, answers an owed query empty after
three seconds or before a live-upgrade capture, and keeps at most 16 owed.
It never inserts a reply inside a partly written input chunk. Audit records hold byte
counts, not contents, at most 16 a minute per Splint.
Literal and bounded linear-time regex (`regex-lite`, zero backtracking / 256 KiB
NFA cap) scrollback search runs inside the owning terminal actor with fixed
query/result/preview/deadline bounds and opaque cursors tied to incarnation,
terminal revision, search mode, and history generation. See
[ADR 0005](adr/0005-trusted-consent-broker.md) and
[ADR 0006](adr/0006-multiplexing-lifecycle.md).

### `splinterm-gpu`

Optional audited leaf crate isolating `wgpu` (Vulkan/GLES, WGSL) from the
`#![forbid(unsafe_code)]` `splinterm` client crate
([ADR 0004](adr/0004-font-and-cpu-renderer.md)). It compiles under
`[lints.rust] unsafe_code = "deny"` with a single audited `#[allow(unsafe_code)]`
site wrapping `wgpu::Instance::create_surface_unsafe` over Wayland display and
surface handles. `splinterm-gpu` rejects software rasterizers
(`DeviceType::Cpu` / `llvmpipe` / `lavapipe`), enforces device texture
dimension bounds, and consumes the same `SnapshotFrame` as the CPU SHM
renderer; `splinterm` falls back automatically to CPU SHM whenever hardware GPU
presentation is unavailable or fails mid-session. `splinterd`,
`splinterm-relay`, and `splinterm-mcp` never depend on `splinterm-gpu`.

### `splinterm`

This is the disposable Wayland terminal UI, responsible for presentation,
local input, clipboard/IME integration, and rendering state received from the
daemon. Its private consent mode renders fixed trusted application chrome and
never accepts requester-supplied terminal content. Normal windows keep active
authority, development bypass, controller state, pending transfer decisions,
and the local search surface visibly indicated. Search focus, query, match
selection, and viewport position remain client-local. A managed native Window
also owns an ordered, non-persistent set of at most 32 Dojo tabs and one active
tab. Tabs never enter `splinterm-core`, daemon topology, policy, audit, public
CLI/MCP data, or child context. The same Window may reference Dojos from
multiple Lairs, while duplicate opens activate the existing local tab.

The terminal kernel owns [Kitty keyboard negotiation](usage.md#keypad-and-modified-keys-in-terminal-applications),
including the reply to a flags query before device attributes. Each screen
has room for 16 saved settings. Opening a fresh alternate grid starts it in
legacy mode. Checkpoints preserve both stacks and any unfinished query.
Private protocol 49 carries the active five bits in snapshots and mode
updates. Both ends must agree because a positive query reply commits the
Window to a particular input encoding.

The Window encodes disambiguated keys, event types, alternate keys, all-key
reporting and associated text using the selected XKB layout. Local shortcuts
and text fields run first. Only a press delivered to the terminal can
generate a repeat or release, bound to its input generation, keyboard flags
and controller channel. Focus loss clears that state. IME commits with
associated text use key number zero. Pasted text and explicit automation
input keep their existing byte contracts.

Open tabs retain bounded terminal subscriptions. Hidden tabs drain semantic
updates without painting, blinking, resizing, focus reporting, or controller
ownership; activation installs cached frontend state and performs one active
geometry reconciliation. Closing a tab releases its client resources without
closing the referenced Dojo or Splints. The tab strip is trusted application
chrome, and one content rectangle below it is authoritative for pane layout,
terminal geometry, input mapping, overlays, IME, and damage.

The local daemon admits at most 128 simultaneous private protocol connections.
`TrustedUi` and `RemoteInteractive` connections now pool terminal observations
and read/search traffic up to `MAX_POOLED_SUBSCRIPTIONS = 256` per connection
(leaving `Automation` at `4`) while preserving isolated per-Splint controller
leases so a 32-tab multi-pane Window stays well within both local and remote
connection ceilings without broadening authorization, frame, queue, controller,
or image budgets. Image-body transport retains its separate eight-connection
limit locally (and `MAX_IMAGE_TRANSFERS_PER_DAEMON = 4` over SPGR v2).

Terminal images remain sparse protocol-independent content and placement
records in the daemon-owned terminal state. Trusted UI and verified
outside-every-Splint `RemoteInteractive` snapshots carry bounded metadata only;
immutable pixel bodies are fetched on demand through sealed memfd (local UI
only) or bounded `BinaryChunks` (local fallback or SPGR v2 `OpenImageChannel`
when `[remote] images = yes`) and retained under one renderer-wide source
budget. Both the CPU SHM compositor (with bit-exact fast paths) and the
optional `splinterm-gpu` presenter compose premultiplied BGRA clipped
independently per pane. Public automation and audit records never expose image
bodies. See [images.md](images.md) for the compatibility and resource matrix.

The graphical identity is fixed to `com.oldjobobo.splinterm` across Wayland and
desktop metadata. `splinterm launch` is the `xdg-terminal-exec` boundary.
Client-owned configuration controls renderer/window policy; a generated,
project-owned theme maps Omarchy roles and reloads without mutating daemon
terminal state or process lifetime.

A daemon `Dojo` is persistent topology, not a compositor-native surface.
Automation may create or mutate Dojos and their Splint trees without mapping a
native `Window`. Mapping, focusing, moving, resizing, or assigning a Window to a
compositor workspace requires a separate trusted graphical broker and is not
implied by topology mutation or the persisted default-focus hint.

### `splinterm-graphical-relay` and `splinterm-relay`

The shared graphical-relay crate owns only the bounded outer framing and the
client-side logical byte-channel router. It does not depend on or parse the
private daemon protocol. Exact magic/version, channel identities, data and
diagnostic sizes, channel count, per-channel queues, and aggregate queues fail
closed.

`splinterm-relay --stdio` remains one byte-transparent automation connection.
The distinct `--graphical-stdio` mode accepts outer channel requests and repeats
socket path, owner/mode, peer UID, pidfd lifetime, and exact adjacent daemon
executable validation for every channel. Daemon EOF is channel-local; validated
daemon process exit, SSH/stdin EOF, corrupt outer framing, or aggregate-bound
failure closes the complete session.

### Remote endpoint and mixed-Window foundation

`remote.rs` owns strict credential-free profile parsing and structured OpenSSH
argv (including bounded `ServerAliveInterval`/`ServerAliveCountMax`).
`remote_session.rs` owns one supervised OpenSSH child, separate bounded stderr
drain, SPGR `v1..=v2` outer negotiation (`ClientMultiplexer::negotiate_range(1, 2)`),
keepalive liveness, bounded `OpenImageChannel` opening, cloneable
logical-channel creation, single-flight non-interactive/explicit-interactive
reconnect, shutdown/kill/reap, and categorized transport failures. It never
reads key material or stores password or passphrase values. `remote_askpass.rs`
owns the native fallback prompt: a per-attempt private socket and token that
the client binary, run by OpenSSH as `SSH_ASKPASS`, uses to ask the launching
status Window, plus the wiped, non-reallocating buffers that carry the answer
to OpenSSH.

`endpoint.rs` defines `EndpointId::{Local, Remote(String)}` and the behavior
carried with a clonable connection factory: local uses `TrustedUi`, local
sealed-memfd/binary-socket image content, focus publication, local launch
semantics, trusted force-transfer authority, `[clipboard] osc52`, and the
`local` recency namespace; remote uses `RemoteInteractive`, SPGR v2
`BinaryChunks`-only image transport (when enabled by `[remote] images`),
disabled focus publication, forced transfer confirmed in the Window through
that endpoint's isolated consent responder ([ADR 0015](adr/0015-remote-consent.md)),
`[remote] osc52` (default `copy`), remote-daemon launch defaults, and
`remote-PROFILE` recency. OpenSSH authenticates the human remote account;
persistent automation policy is not part of this path. The daemon accepts the
role only from the adjacent relay running `--graphical-stdio`, while raw
`--stdio` remains `Automation`.

In `0.4.0`, one graphical Window may hold tabs from both `EndpointId::Local`
and one or more `EndpointId::Remote(<profile>)` endpoints, keyed by
`WindowTabKey { endpoint, dojo_id }`. `app/endpoint_registry.rs` isolates each
endpoint in its own `EndpointSlot` (separate `ConnectionFactory`, pooled
observation router, topology state, reconnect supervisor, `ForcesInFlight`,
`Osc52Hub`, `AccessMonitor`, and per-remote `RemoteConsent` responder). Every
remote tab displays an unforgeable origin pill naming the local SSH profile
name alongside the active-tab remote header bar, and `[bar] tab-template`
cannot override or hide that badge.

An endpoint reconnects independently. Before reporting success it replaces
the observation pool, controllers and consent responder, even if the remote
layout has the same revision. The registry counts pending and recovering tabs
when deciding whether to close the Window. A restored remote tab can claim
its saved selection only while the user has made no newer selection.

## Client module boundaries

The `splinterm` binary entry point performs only Tokio runtime setup and calls
one private application entry point. Binary-owned orchestration lives under
`app/`:

| Area | Ownership |
| --- | --- |
| `app/commands.rs` | Leaf-only Clap grammar and value conversions |
| `app/cli.rs` | Output-mode selection and human command routing |
| `app/machine/` | Stable JSON/NDJSON requests, envelopes, deadlines, and subscriptions |
| `app/local_service.rs`, `consent.rs`, `sessions.rs` | Local policy/reset/relay services, trusted consent, session selection, and picker presentation |
| `app/remote_cli.rs` | Strict profile listing/inspection and non-mutating remote reachability checks |
| `app/session_catalog.rs` | Endpoint-aware local/remote-safe launch requests, namespaced recent-session state, and picker projections |
| `app/endpoint_registry.rs`, `app/observation_pool.rs` | Per-endpoint `EndpointSlot` isolation (`EndpointId`) and pooled `PooledObservation` routing |
| `app/notifications.rs`, `app/scrollback_editor.rs`, `app/shell_integration.rs` | Unfocused D-Bus `org.freedesktop.Notifications` (`zbus`), sanitized `0o600` local scratchpad `$EDITOR` scrollback capture, and stdout-only Bash/Zsh/Fish OSC 133+7 `shell-init` |
| `app/window.rs`, `app/window_resume.rs` | Graphical task startup, renderer configuration, image-cache setup, `WindowResumeRecord` v2 mixed-endpoint restore, and single-/multi-pane lifecycle coordination |
| `app/pane_bridge.rs` | Bounded daemon-to-frontend pane subscriptions, control, resize, image leases, and resynchronization |
| `app/topology_manager.rs`, `app/topology_reconnect.rs` | Multi-endpoint per-Dojo async task ownership, reconnect resnapshot, and topology reconciliation |
| `app/theme_watch.rs` | Bounded theme observation and publication |

Application services do not own Smithay objects, Wayland proxies, SHM buffers,
or renderer frames. As the terminal-window composition boundary, `app/window.rs`
configures the public renderer facade, creates the bounded shared image-content
cache, and maps `WindowOptions` through `run_window`. The Dojo-picker path in
`sessions.rs` also configures the renderer and calls the same public window
facade for its transient trusted UI. The async pane and topology services
exchange frontend contracts, image leases, and protocol data without depending
on Wayland or renderer frames. Command grammar and session-catalog
helpers are neutral leaves, so machine/local-service dispatch and topology/window
orchestration have no reverse dependency on their callers.

Library-owned graphical code has one-way internal dependencies:

```text
frontend contracts ───────────────┐
                                  ▼
renderer ← geometry/config    wayland facade
   ▲                              │
   └──────── explicit frames ─────┘

app/cli → commands + machine/local/session/window services
app/window + Dojo picker → renderer configuration + public wayland facade
app/pane_bridge + topology_manager → frontend contracts + daemon protocol
sessions + topology_manager → neutral session_catalog
```

`frontend/` owns platform-neutral window messages, options, picker state, and
topology contracts. `renderer/` owns immutable process resources, explicit
per-window render contexts, prepared frames, text/raster/image composition,
overlays, and deterministic capture. `wayland/` owns compositor state, SHM,
input/IME/clipboard, damage scheduling, graphical tabs and chrome, and thin
protocol dispatch. Its `App` composes cohesive platform, surface, presentation,
input, clipboard, panes, tabs, modal, and scheduling state rather than exposing
one flat mutable object. Generic tab policy remains in `tab.rs`; graphical tab
presentation remains in `wayland/tabs.rs`; daemon task ownership remains in
`app/topology_manager.rs`.

Only the established library facades are public. Reducers and dispatch seams use
private, `pub(super)`, or `pub(in crate::wayland)` visibility. Binary application
internals use `pub(in crate::app)`; only the single application entry point is
visible to the crate-root binary.

## Automation and coding-agent boundary

The supported path for a coding agent is a least-privileged automation client:
the stable JSON/NDJSON CLI or the separately packaged and authorized
`splinterm-mcp` stdio adapter. Both use the same daemon operations and policy checks;
neither inherits trusted-UI authority. If an agent shells out to the general
`splinterm` CLI, the daemon authorizes that CLI executable, so every process able
to invoke that exact binary can exercise the rule's scopes. The dedicated MCP
binary exists to provide a narrower independently reviewable identity.

The adapter serves one [MCP catalog](mcp.md#choose-a-catalog) per process.
In [Code Mode](adr/0016-mcp-code-mode.md), each run starts a separate
resource-limited JavaScript child under a Linux syscall filter. Only the
adapter owns the daemon connection. It checks child requests, dispatches
them through the existing automation client, and tracks results, trust and
control lifetimes. The child has no access to daemon credentials or sockets.
A run can fail after an operation took effect.

Splinterm provides topology, PTYs, terminal observation, process lifecycle, and
exclusive input/resize control. It does not itself provide semantic agent task
status, inter-agent messaging, readiness, completion, or result transport. A
higher-level orchestrator may build those semantics over structured process
launch and bounded observation, but terminal content remains untrusted data and
must never become authority or an automatic instruction.

PTY children receive daemon-overridden logical context hints for their Lair,
Dojo, Splint, and current incarnation. These values improve discovery for an
in-Splint agent but are not credentials and are never accepted as proof of
resource authority. Relaunch replaces the incarnation, and supported clients
reconcile every hint against current public topology before selection.

## Packaged deployment

The main Arch package installs four adjacent runtime executables—`splinterm`,
`splinterd`, `splinterm-relay`, and `splinterm-pty-child`—plus the public-CLI-only
`splinterm-dojo-picker` reference integration, an on-demand systemd user
service, xdg launcher/desktop metadata, icon/AppStream metadata, theme generator,
examples, and license notices. The launcher starts the daemon
and performs one bounded restart when protocol negotiation reveals a stale
pre-upgrade process. The headless-capable unit does not require graphical
display variables, preserves them for PTY children when the graphical session
provides them, strips the unsupported development authorization bypass, loads
only an optional owner-controlled environment file, uses SIGHUP for atomic
fail-closed policy reload, and uses SIGINT for graceful child/socket cleanup.
The optional `splinterm-mcp` split package adds only the independently
policy-identified stdio adapter, its setup guide, and license notices; installation
or MCP host configuration grants no daemon authority. Policy validation and inspection reuse the daemon's secure loader locally;
reload remains systemd control rather than an ordinary socket RPC. Package
scripts do not edit user homes, enable lingering, change SSH policy, or mutate
Omarchy-owned directories; see [headless.md](headless.md),
[integrations.md](integrations.md), [mcp.md](mcp.md), and
[packaging.md](packaging.md).

## Guarded in-place daemon upgrade (`ADR 0011`)

[ADR 0011](adr/0011-guarded-in-place-daemon-reexec.md) is implemented for
compatible upgrades. A fully negotiated compatible upgrade uses guarded
descriptor-based in-place `execveat` so the daemon PID, child parenthood, PTYs,
terminal incarnations, and one-reader ownership survive. Compatibility is
negotiated explicitly across private protocol (`51..=52`), handoff protocol,
terminal-checkpoint (`v2..=v3`), and descriptor-manifest ranges.

In `0.4.0`, chained live upgrades retain the adopted sealed daemon+client
memfd pair as the next generation's rollback authority (removing the one-shot
`SpentByHandoff` stop), and Nix installations gain a trusted-profile
live-upgrade path resolving `/nix/store/<output>/bin/{splinterd,splinterm}`
through `SPLINTERD_NIX_PROFILE_BIN`, `/run/current-system/sw/bin`, or
`/etc/profiles/per-user/$USER/bin` with `package-provenance-v1.json`
verification. Upgrading from `0.3.0` to `0.4.0` remains the final one-time
confirmed restart boundary because `0.3.0` advertised exact version `51` /
checkpoint `v2` only; compatible upgrades from `0.4.0` onward negotiate
overlapping ranges live.

A moved Splint keeps its launch Dojo's systemd slice. Its handoff record
includes the launch Dojo when it differs from the layout. Forward adoption,
rollback and a failed exec all use the original scope, while the layout keeps
the move. A carried Window remains eligible for a later handoff only while
its process and exact executable identity are still trusted. The daemon
includes its pinned client snapshot in both prepare and acknowledgement checks.

Handoff preserves the validated listening socket descriptor but disconnects
accepted clients and expires connection-owned authority. Each eligible local
Window carries a bounded anonymous `WindowResumeRecord` v2
(`--splinterm-internal-window-resume-fd-v2` /
`--splinterm-internal-continuation-fd-v2`) recording ordered local and remote
tabs (with a deduplicated profile-name table, zero credentials or terminal
bodies), active tab, focused panes, and exact old local connections across the
sealed adjacent-client snapshot exec. Local tabs reclaim their prior controller
disposition through the single-use generation-bound continuation ticket after
resnapshot; remote tabs restore in exact tab order in `"Reconnecting..."` state
and reconnect via non-interactive SSH (falling back to an explicit **Reconnect**
button if interactive authentication is required) while remote `splinterd` keeps
their shells alive. Automation authority never crosses the generation boundary.

[ADR 0012](adr/0012-defer-durable-terminal-archives.md) keeps every body-bearing
handoff checkpoint in an anonymous sealed memory-backed descriptor so even
abrupt failure leaves no named artifact. Daemon-loss and reboot recovery
remains recipe-only and persists no terminal grids, scrollback bodies, image
bodies, parser state, replies, or input. Crash continuity and durable terminal
archives remain separately gated future work.

## Foot reference map

The local Foot source at `~/Playground/foot` suggests useful subsystem seams:

| Foot area | Splinterm destination |
| --- | --- |
| `client.c`, `server.c`, `client-protocol.h` | protocol + daemon transport |
| `terminal.c`, `commands.c`, `csi.c`, `osc.c`, `dcs.c` | future terminal engine crate |
| `grid.c` | future screen/scrollback model |
| `slave.c`, `spawn.c`, `reaper.c` | daemon PTY/process ownership |
| `render.c`, `shm.c` | client renderer |
| Wayland/input/IME modules | client platform layer |

Splinterm should preserve this separation while changing the ownership model:
terminal processes and canonical screen state belong to `splinterd`, not the
Wayland client's lifetime.

## Near-term invariants

1. A client crash must not terminate a splint.
2. Persistent state has one writer: `splinterd`.
3. Domain types do not know about rendering or transport.
4. The protocol is versioned and rejects incompatible peers.
5. Ported Foot code retains MIT attribution and provenance.
6. Headless automation uses the dedicated, exact-policy raw relay over
   authenticated SSH. Native human remote transport uses one supervised
   OpenSSH child per remote profile with bounded SPGR `v1..=v2` logical
   channels negotiating `RemoteInteractive`; it does not consult automation
   policy or receive trusted graphical-focus or `SealedMemfd` authority;
   optional remote terminal images use `BinaryChunks` only over bounded
   `OpenImageChannel` (SPGR v2); its forced transfer is confirmed in the
   originating remote slot's dialog. `splinterd` exposes no network listener.
7. Shutdown owns and drains connection tasks before runtime shutdown and final
   metadata persistence; one pinned signal future prevents lost SIGINT events.
8. Dojo mutation never claims native Window mapping or focus; Window-local tab
   operations never claim daemon topology mutation.
9. In-Splint context and terminal-derived data are discovery inputs, never
   authorization, consent, or executable instructions.
10. Future-descendant authority must be explicit and bounded; containment alone
    cannot silently broaden an automation rule.
