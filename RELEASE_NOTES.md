# Splinterm 0.4.0

Open local shells and SSH sessions in one Window. Move a running pane into
another Dojo, keep an editor in a floating scratchpad, or jump straight to
the output of your last command.

## Before you upgrade

**Save your work before moving from 0.3.0 or earlier. This upgrade requires
one daemon restart, which ends every running shell and program in Splinterm.**
Back up your configuration and private layout file, normally
`~/.local/state/splinterm/topology.json`. Use a terminal outside Splinterm
for the upgrade.

- The guarded installer stops the user service after confirmation. A direct
  Pacman installation leaves the old daemon running. When ready, confirm the
  launcher's restart prompt or run `systemctl --user daemon-reload` followed
  by `systemctl --user restart splinterd.service`. Reopen your Windows.
- Update both ends of remote connections and restart any MCP clients. A
  connection using protocol 51 can still observe tiled panes. Floating panes,
  regular expressions and the new layout operations require protocol 52.
- For later compatible upgrades, run `splinterm upgrade` to check eligibility
  before using `splinterm upgrade --now`. Keep the running Nix generation
  available until the upgrade completes.

See the [upgrade guide](https://github.com/ministry-of-taste/splinterm/blob/v0.4.0/docs/packaging.md#upgrading-to-040) for the restart
boundary and [NixOS instructions](https://github.com/ministry-of-taste/splinterm/blob/v0.4.0/docs/nixos.md#executable-identity-and-upgrades)
for trusted profile selection.

## Work across machines

Use **Ctrl+Shift+H** to open an SSH profile alongside your local tabs. Check
the profile label before typing. Each endpoint has its own controls, image
transport and clipboard policy. Remote OSC 52 defaults to copy only. Set
`images = no` under `[remote]` for text-only sessions.

Splinterm can restore tabs and reconnect an interrupted remote session
without replaying input. If a connection needs credentials, reconnect it
explicitly. Closing the last tab for one endpoint keeps other tabs open.

## Arrange running shells

- Use `swap`, `rotate`, `transpose`, `equalize`, `break-pane` and `join-pane`
  to rearrange panes. Double-click a divider to split the space evenly.
- Create a floating scratchpad with **Ctrl+Alt+N**, toggle it with
  **Ctrl+Shift+G** and close it with **Ctrl+Alt+W**. A Dojo holds up to eight.
- **Ctrl+Shift+I** sends keys to visible tiles you already control in the
  active tab. Check the warning banner and highlighted panes before typing.
  Mouse reports and pastes stay with their individual targets.
- Export a layout with `splinterm preset export`. Automation clients can use
  the new layout and shell operations through JSON, MCP Code Mode or the
  expanded set of 46 classic MCP tools.

## Navigate command output

Run `splinterm shell-init bash`, `splinterm shell-init zsh` or
`splinterm shell-init fish` to print optional shell hooks. With prompt marks
available, use **Ctrl+Alt+PageUp** or **Ctrl+Alt+PageDown** to move between
prompts and **Ctrl+Shift+X** to copy the last command's output.

- Toggle regular expressions with **Alt+R** and case sensitivity with
  **Alt+C** in search. Use **Ctrl+Shift+Space** to select a hint.
- **Ctrl+Shift+E** opens a bounded, sanitized scrollback capture in a local
  editor. Remote captures open in a separate temporary local workspace.
- Working-directory hints, hyperlinks, progress indicators and desktop
  notifications follow terminal updates. Notifications are rate-limited
  and suppressed while the Window has focus.

## Rendering and packaging

The optional Vulkan/GLES renderer falls back to CPU shared memory. History,
control and upgrade notices use CPU rendering so the painted controls and
their input regions agree. Set `backend = cpu` under `[renderer]` to select
CPU rendering throughout. Bar templates and a titlebar fallback are also
available.

Source packaging now covers additional architectures and includes Fedora and
Debian recipes. See [product status](https://github.com/ministry-of-taste/splinterm/blob/v0.4.0/docs/status.md#upcoming-040-development-status)
for the platforms and graphical checks still awaiting acceptance.
