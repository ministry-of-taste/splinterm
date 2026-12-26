# Working on Splinterm

## Everyday workflow

1. Check `git status -sb`, fetch `origin` and follow §0 **before editing**.
2. State the immediate change and its checks once. Work in small, ordered steps.
3. Run `./dev check --plan` to see the checkout, base, changed files and commands.
   Run `./dev check` after a coherent change. For an approved 0.1 patch add
   `--base origin/maint/0.1`. Use `--full` at an integration or release boundary.
4. Inspect the actual diff, run `git diff --check`, record evidence and get
   independent review. Ask before pushing, publishing or running graphical tests.

See [Contributing](CONTRIBUTING.md#standard-validation) for prerequisites and
focused checks, [status](docs/status.md) for current scope and
[architecture](docs/architecture.md) for ownership and protocol boundaries.

## 0. Branches and worktrees

- **0.1** Keep the root `main` worktree for fetch, inspection, review, approved
  integration and releases. No task edits or commits there. Partition and
  preserve existing changes first. Never stash, move, commit, delete or carry
  over unrelated files. If ownership is unclear, stop and ask.
  [Create a short-lived branch and dedicated worktree](CONTRIBUTING.md#branch-and-worktree-workflow)
  per milestone from reviewed `origin/main` (`origin/maint/0.1` only for an
  authorized 0.1 fix). Confirm branch and path before editing.
- **0.2** One writer per branch and worktree. Return fixes to that writer.
  Serialize dependencies and overlapping edits, especially `wayland.rs`,
  `keymap.rs`, `action_menu.rs` and release or package files. Read-only
  scouting, review and validation may share the checkout.
- **0.3** Before merge, pass focused and appropriate non-graphical checks,
  inspect the diff and obtain independent review. Record commands, outcomes
  and residual risks in the PR. Prefer squash into the owning branch. Verify
  the merge before removing its task branch and worktree.
  [Maintenance releases](docs/release-automation.md#merging-maintenance-releases)
  require a true merge into `main` before other work lands and explicit
  approval each time for temporary repository settings changes. Candidates,
  promotions, tags and publication are restricted to `main` and `maint/0.1`.
  Use the same authority branch and separate approvals for candidate and promotion.

## 1. Delegation and review

- **1.1–1.2** Routine agents needed for authorized work need no extra approval.
  Ask first for concurrent writers (separate branches and worktrees), material
  scope or cost increases, graphical tests or destructive or irreversible work.
- **1.3–1.5** A review with findings succeeded. The parent fixes in-scope issues
  and revalidates without asking again. Ordinary limits are one scout or
  planner, one writer, two fresh read-only reviewers, one justified fix writer
  and one review round. Ask before exceeding any limit.
- **1.6–1.9** Before delegating, follow the
  [assignment and review rules](docs/agent-delegation.md#assignment-and-review).
  Announce role, task, files and validation command. Report scope and outcome.
  Do your own debugging, checks and diff inspection before review. Use fresh
  reviewers only for a coherent milestone. Remote agents gain no extra authority.

## 2. Execution and approval

- **2.1–2.3** Routine reads, edits and non-graphical checks within scope are
  authorized. Give one notice and validate once per coherent milestone.
- **2.4** Ask for product or scope decisions, destructive or irreversible
  actions, pushing or publishing, graphical tests and unexpected material
  increases in cost or agent count.
- **2.5** Diagnose a failed expensive command and explain the next bounded
  attempt before retrying it.
- **2.6** Obtain explicit approval once for the entire bounded graphical
  sequence, naming the target Window, permitted focus and input, smoke case,
  matrix and cleanup. Run one guarded smoke first. Continue only on success.

## 3. Graphical testing

- **3.1** Run every Splinterm graphical smoke, matrix, capture, benchmark and
  packaged acceptance case through `tools/testbed/omarchy-vm.sh` in the
  persistent Omarchy VM. Default to an isolated Window on guest workspace 8 / `Virtual-1`.
  Follow [the graphical guardrails](CONTRIBUTING.md#graphical-test-guardrails).
- **3.2** Record the approved target's address, PID, workspace, monitor,
  geometry, original focus, cursor, scale and transform. State exact actions
  and cleanup. Focus, raise, resize or send bounded input only to that Window,
  by exact address when possible. Prefer guest-native input, with bounded
  QMP as fallback. Watching the viewer grants no control. Protect pre-existing
  Windows, shells, daemons and production topology.
- **3.3** Abort on uncertain identity, misdirected input, unrelated movement
  or unintended viewer input. After each case clean only private test resources,
  restore workspace, focus, monitor state, cursor, size and position, verify the
  guest workspace is empty and report anything unrestored.
- **3.4** Host graphical testing is an exception requiring separate explicit
  approval of the complete sequence. Launch without focus on inactive, empty
  workspace 8 on DP-2 unless the user names the exact active host Window.
  Apply the same targeting, abort and cleanup rules.

## 4. Repository safety

- **4.1–4.2** [Splinterm contracts](docs/adr/0013-splinterm-owned-renderer-acceptance.md)
  govern releases. Optional Foot comparisons use Foot 1.27.0 at
  `3c5b584b0eafa772eb4376fb6eaf6643399e190e`. Never modify the canonical
  checkout, translate images, broadly widen tolerances or silently regenerate references.
- **4.3** Completion requires recorded validation and recorded review.
- **4.4** Before identity, upgrade, installation or packaged acceptance work,
  follow [the trusted-UI and installation rules](docs/packaging.md#trusted-ui-identity-and-installation).
  Preserve the adjacent client's device and inode check at `Hello`, per-request
  process identity and the documented same-process and sealed-snapshot exceptions.
  Never shadow the packaged client. Ask before replacing a Pacman-owned binary
  even in the guest. Use the approved VM package actions, including
  `package-install --confirm-guest-install`. Never replace a workstation package
  for graphical acceptance.
