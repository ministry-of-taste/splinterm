---
title: Installation
description: Install or upgrade Splinterm on Arch Linux and Omarchy.
---

Splinterm **0.3.0** is built and validated for **x86_64 Omarchy and Arch Linux** running native Wayland under Hyprland. See [Current status](/docs/status/) for exact platform limits and NixOS notes.

**Upgrading an existing installation?** [Save your work first](#upgrading-to-030). Restarting ends running shells.

## Install from AUR (recommended)

Both AUR recipes now specify 0.3.0-1, including the matching optional MCP packages. Check the version your helper offers before confirming.

The `splinterm-bin` package downloads verified prebuilt binaries and pulls in `xdg-terminal-exec` without compiling Rust locally. For the terminal alone, run this command with `yay` or `paru`.

```bash
yay -S splinterm-bin
```

If you already use MCP or want to add it, use the following command instead. The adapter requires the exact version of the main package, so upgrade both together.

```bash
yay -S splinterm-bin splinterm-mcp-bin
```

Prefer compiling locally? Source-built `splinterm` and `splinterm-mcp` packages are on AUR as well (switching between source and `-bin` packages prompts once to replace the conflicting package).

:::note[Checking the AUR version]
Both the AUR and the [release installer](#install-with-installsh) can supply prereleases. For exactly 0.3.0, use the [GitHub release packages](https://github.com/ministry-of-taste/splinterm/releases/tag/v0.3.0) or [build the release tag](https://github.com/ministry-of-taste/splinterm/blob/main/docs/packaging.md#build-without-installing).
:::

## Recommended on Omarchy

Omarchy's default Hyprland rules don't tag Splinterm as a terminal yet. Until they do, Omarchy's universal `Super+C` sends a regular `Ctrl+C` (interrupt) instead of copying, `Super+V` sends `Ctrl+V`, and Omarchy's terminal transparency and `Ctrl+Space` input-method rules skip the window.

Run this once after installing:

```bash
splinterm integration omarchy enable
splinterm integration omarchy status
```

That adds a small user-owned Hyprland rule for the `terminal` tag, sets Splinterm as your default terminal, and runs the Omarchy screensaver inside Splinterm. Everything it touches is reversible with `splinterm integration omarchy disable`.

Until the tag is in place, the first Splinterm window on Omarchy 4 shows one desktop notification as a reminder. To silence it without enabling the integration, add `omarchy-integration-hint=no` under `[main]` in `config.ini`.

## Upgrading to 0.3.0

**The private protocol changed.** Moving from 0.2.0 or 0.1.x requires restarting `splinterd`. Save your work, back up your layouts and upgrade from a terminal outside Splinterm. Restarting ends every running shell.

- `./install.sh` and `tools/package/upgrade-local-package.sh` stop the active user service after confirmation, before replacing the packages.
- Installing directly with Pacman leaves the running daemon alone. Accept the next launcher's restart prompt when ready, or run `systemctl --user daemon-reload` followed by `systemctl --user restart splinterd.service`.
- Update remote endpoints and any MCP adapter together. [Code Mode](/docs/mcp/) is now the default. If your agent depends on individual tool permissions, set `SPLINTERM_MCP_SURFACE=classic` in the adapter environment before upgrading. Review automatic approvals and restart the agent host after the update.

Reopen your Splinterm windows and press `Ctrl+Shift+S` to [review and restore a saved layout](/docs/sessions/). This starts new processes. It cannot recover unsaved changes in an editor or an interrupted program's memory.

## Install with `./install.sh`

If you'd rather skip an AUR helper, clone the repository from a terminal not owned by `splinterd` and run the release installer:

```bash
git clone https://github.com/ministry-of-taste/splinterm.git
cd splinterm
./install.sh
```

The script fetches the newest published SemVer release (including prereleases), verifies the release manifest digest and package checksums, saves an emergency snapshot of the previous binaries for manual recovery, installs through Pacman, and verifies the installed client identity. GitHub CLI login is optional; anonymous downloads work out of the box.

To build and package your current committed `HEAD` locally instead:

```bash
./install.sh --source
# Or include the full package test suite:
./install.sh --source --check
```

:::caution[Source mode uses committed HEAD only]
`./install.sh --source` intentionally ignores uncommitted changes in your working tree. Check out the exact `v0.3.0` tag if you want to compile the published stable release from source rather than the tip of `main`.
:::

## What installation leaves untouched

Installing the package will never:

- change your default terminal;
- edit your Omarchy or Hyprland configuration;
- enable systemd user lingering; or
- install or authorize the optional MCP adapter.

Ready to try it? Head to the [quickstart](/docs/quickstart/). If you installed the MCP adapter, continue to [MCP adapter setup](/docs/mcp/)—installing the binary alone grants no access.
