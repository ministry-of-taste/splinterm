# Splinterm 0.3.0

You can now bring a stopped layout back from **Recent Dojos**. Open the
picker with **Ctrl+Shift+S**, review the commands and directories, and
restart just the panes that need it. Creating another workspace keeps
your history intact.

This release also adds the Kitty keyboard protocol, makes Code Mode the
default for the optional MCP adapter, and improves recovery when a pane
loses its connection.

## Before you upgrade

**Save your work first. Moving from 0.2.0 or 0.1.x to 0.3.0 requires a
daemon restart. It ends all running shells and programs in Splinterm.**
The private protocol changed from 48 in 0.2.0 to 51 in 0.3.0. Update the
client, daemon, optional MCP adapter and any remote endpoints together.

- Use a terminal outside Splinterm for the upgrade. Back up your saved
  layouts and configuration first. The default layout file is
  `~/.local/state/splinterm/topology.json`. Treat it as private because it
  can contain commands and paths.
- **Using `install.sh` or `tools/package/upgrade-local-package.sh`?** Once
  you confirm, the script stops the active user service **before** replacing
  packages. Running shells end during installation.
- Installing directly with Pacman leaves a running daemon alone. When
  ready, accept the launcher's restart prompt or run
  `systemctl --user daemon-reload` and `systemctl --user restart splinterd.service`.
  Nix installations also require a restart. Reopen your Windows afterwards.
- If your agent configuration depends on individual MCP tool names or
  permissions, set `SPLINTERM_MCP_SURFACE=classic` in the adapter’s
  environment before upgrading. Restart the agent host to pick up the
  updated adapter. Review any automatic approvals before using Code Mode.
- Before downgrading, save a fresh copy of the layout file. Older versions
  can reject catalogs above their previous limits and policies using the
  new system MCP rule.

See the [upgrade guide](https://github.com/ministry-of-taste/splinterm/blob/v0.3.0/docs/packaging.md#upgrading-to-030)
for the supported x86_64 Arch Linux and Omarchy packages.

## Pick up a layout after a restart

- **Recent Dojos** and `splinterm dojos` show running work first. A
  **restore 2** row means two panes can be started again. Filter by name,
  open the preview and use **Page Up** or **Page Down** for long commands.
  **Cancel** is selected by default.
- Confirming **Restore** opens the layout and starts only the stopped
  panes you reviewed. Running panes keep their processes. If another pane
  exits during review, open a fresh preview to include it.
- The Explorer can restore a detached layout with both running and stopped
  panes when the stopped panes have valid launch information. Use **All**
  to find older entries. `splinterm reopen` still attaches to running work.
- Creating a new workspace no longer evicts an older one. The fixed limits
  of 64 workspaces, 64 Dojos per workspace and 256 saved panes overall are
  gone. The catalog has a shared 1 MiB metadata budget. A single Dojo can
  contain 256 panes. The separate limit of 256 concurrent processes remains.
- A clean shutdown can omit empty generated workspaces and untouched
  one-off shells that exited. Named, organized, saved and pinned work
  stays available. A failed save preserves the last readable catalog.

Restore uses the saved layout, launch commands and working directories.
It starts fresh processes. Process memory, shell state, scrollback and
terminal images do not survive a daemon restart.

## Keyboard support for terminal applications

Applications can negotiate all five Kitty keyboard enhancements per pane.
They can distinguish keypad Enter from Return, keypad digits and operators
from their main keyboard equivalents, and Ctrl+I from Tab. Applications
can also request repeat and release events, modifier information, alternate
keys and associated text.

No configuration is required. Ordinary shells keep their normal input.
Window shortcuts take precedence, and returning from the alternate screen
restores the original keyboard mode.

## MCP Code Mode

The optional adapter now offers **`splinterm.run`** and **`splinterm.docs`**
by default. An agent can use one JavaScript call to find a pane, wait for
output, search history and return just the lines it needs. For example,
with read access to the current pane, this returns the last 12 visible lines.

```js
const pane = await sp.self()
if (!pane) return null
const {text} = await sp.screen(pane)
return text.trimEnd().split("\n").slice(-12)
```

- Each run gets an isolated JavaScript worker with time, memory and
  operation limits. The daemon checks each operation against consent and
  policy. Granted input and launch access can execute real commands.
- `sp.waitFor` can wait for matching text or a quiet interval. Scoped
  control ends when the callback exits. Actions check that the target
  process is still the one the agent inspected.
- Writes take effect immediately. If a run stops or times out, check the
  current state before retrying. Earlier actions may already have succeeded.
- The 34 classic tools remain available. Their smaller discovery responses
  expose required arguments directly. Both modes support named keys such
  as Enter, Escape, Tab, Shift+Tab, Backspace and Ctrl+A through Ctrl+Z.

### Optional access across workspaces

On a trusted host, `splinterm policy mcp-template` prints a policy for the
packaged adapter. Add `--nixos` for the NixOS system profile. Installing
the package or printing the template grants no access.

**Enabling this rule lets every client running that adapter as your user
read history, send input, change layouts and start or stop processes
without a prompt in all present, future and temporary workspaces.**
The rule follows protected package updates. It excludes audit access and
permission administration. You can inspect it with `splinterm access list`
even while the adapter is idle.

See [MCP setup and migration](https://github.com/ministry-of-taste/splinterm/blob/v0.3.0/docs/mcp.md)
for permissions, examples and the classic catalog.

## Connection and display fixes

- A pane losing its controller or display stream no longer takes down
  unrelated tabs. The controller can reconnect in view-only mode.
- Queued keystrokes, pastes and file drops stay tied to the original
  controller. Interrupted input is reported and never replayed.
- Slow readers put less pressure on other terminals. Ended subscriptions
  tell the client when it needs to attach again.
- Fixed a terminal parser error that could hide subsequent output while
  the application kept running.
- The Omarchy theme exporter honors the explicit selection background.
  Both Arch source builds compile the native QuickJS objects Rust needs.

[All changes since 0.2.0](https://github.com/ministry-of-taste/splinterm/compare/v0.2.0...v0.3.0)
