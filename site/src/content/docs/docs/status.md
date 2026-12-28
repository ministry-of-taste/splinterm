---
title: Current status
description: What shipped in Splinterm 0.3.0 and where it runs.
---

[Splinterm **0.3.0**](https://github.com/ministry-of-taste/splinterm/releases/tag/v0.3.0) is the current stable release. It was published on 2026-12-28 for **x86_64 Omarchy and Arch Linux** running native Wayland under Hyprland. Both AUR recipes now specify 0.3.0-1, including the matching optional MCP packages.

**Save your work before upgrading.** The move from 0.2.0 or 0.1.x requires restarting the daemon. This ends running shells and programs. See the [upgrade steps](/docs/install/#upgrading-to-030).

### What's new in 0.3.0

- **Recent Dojos** lets you review commands and working directories before restarting stopped panes. Running panes keep their processes. Open the picker with `Ctrl+Shift+S` or `splinterm dojos`.
- **Kitty keyboard protocol** support lets applications distinguish keypad Enter from Return and request press, repeat and release events.
- **[MCP Code Mode](/docs/mcp/)** is the default. An agent can inspect a pane and return just the lines it needs in one call. Each operation still needs permission. Use `SPLINTERM_MCP_SURFACE=classic` to keep the 34 classic tools.
- **Session recovery** keeps unrelated tabs open if a pane loses its display stream. Interrupted input is reported and never replayed.

## Capability summary

| Area | Status |
| --- | --- |
| Native Wayland client | Validated on Hyprland (keyboard, pointer, clipboard, IME, fractional scaling, damage-driven CPU/SHM rendering) |
| Persistent sessions, layouts, and explicit restore | Implemented and validated |
| Transient XDG command windows & `persistent-by-default=no` | Implemented and validated |
| Window-local Dojo tabs, Explorer, and context menus | Implemented and validated |
| Configurable keymaps, searchable help, and Lair controls | Implemented and non-graphically validated; packaged graphical acceptance pending |
| Dojo presets and collision-safe Omarchy Bash helpers | Implemented and validated |
| Vi copy mode and trusted local field editing | Implemented and validated |
| Multi-client controller transfer | Implemented and validated |
| [Native remote graphical windows](/docs/remote/) | Validated over profile-bound OpenSSH; remote image transfer excluded |
| [JSON/NDJSON automation & SSH stdio relay](/docs/automation/) | Implemented and validated |
| [Optional MCP adapter](/docs/mcp/) | Validated split package (`splinterm-mcp-bin` / `splinterm-mcp`) |
| Easy agent access | Released in 0.2.0 (Look / Look and type / Manage grants, visible access, revocation) |
| Explicit agent status | Released in 0.2.0 (VM-accepted icons and focus-gated spinner in Explorer and tabs) |
| Live daemon upgrade | Compatible Arch builds only. Nix installations and upgrades from 0.2.0 or 0.1.x to 0.3.0 require a restart. |
| Terminal images (Sixel, static Kitty, inline iTerm2 PNG) | Documented supported subsets (local sessions only) |
| Arch / Omarchy packaging | GitHub release `v0.3.0`. AUR recipes verified at `0.3.0-1`, including optional MCP packages. |
| NixOS flake & module | Source-built 0.3.0 flake/module with headless checks; wider graphical acceptance separate |
| Other Linux distros / compositors / support lifetime | Not promised |

## Honest boundaries

- **Narrow validated target:** Daily-driver validation covers x86_64 Omarchy and Arch Linux under Hyprland. Future `0.x` releases may still adjust interfaces with documented migration, and no long-term support lifetime is promised yet.
- **AUR can offer prereleases:** The `splinterm-bin` and `splinterm` AUR packages advance to release candidates between stable releases—check the version your helper offers before confirming.
- **Security-conscious, not a sandbox:** Automation is gated by binary identity, scopes, limits, controller leases, and untrusted-output separation, keeping cooperating tools inside approved bounds. It does not isolate hostile code already running as your Linux account.
- **No process checkpointing across daemon stops:** Stopping `splinterd` ends its child shells; saved metadata lets you explicitly **restore** layouts, never resume frozen application memory.
- **AT-SPI scope:** Accessibility covers navigation and status chrome—not full terminal-grid screen-reader support.
- **Topology is separate from window management:** Creating or editing a Dojo via CLI or MCP never focuses, moves, or tiles Hyprland windows.

## Release provenance (`v0.3.0`)

<details>
<summary>Source commit, verification and distribution</summary>

- The release comes from `074a04d7d646bb937f90bb15576907bb8390368b` on `main`.
- [CI](https://github.com/ministry-of-taste/splinterm/actions/runs/52354888263) verified the commit. The [candidate](https://github.com/ministry-of-taste/splinterm/actions/runs/52358833659) built its packages once. The [protected release](https://github.com/ministry-of-taste/splinterm/actions/runs/52374057231) published those bytes and verified all five assets.
- The Omarchy VM checks covered the candidate package, including launch and typing, cancel and restore in Recent Dojos, Tab and Ctrl+I, and a read-only Code Mode request with the matching extracted adapter.
- The candidate manifest has SHA-256 `a55247cb1be80bbdfbb41e193e6c19993d0e15979d6b5ff6a0c8918d4c1fc294`.
- On 2026-12-28, fresh anonymous clones matched all six files from the verified candidate. The AUR source commit is `ca67e17e31a1f2ab9c1468fc88a1c682daa77173` and the prebuilt commit is `cea7076c07434513599aefd1c95439de22046aae`.

</details>

For the full repository-authoritative ledger, see [`docs/status.md`](https://github.com/ministry-of-taste/splinterm/blob/main/docs/status.md) and the [public roadmap](/docs/roadmap/).
