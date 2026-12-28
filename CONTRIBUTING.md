# Contributing

See [current status](docs/status.md) for the stable release, platform limits
and supported product scope.
Keep changes small, preserve crate and authority boundaries, and add focused
tests for domain, protocol, terminal, renderer, or lifecycle behavior.

Read [the architecture guide](docs/architecture.md) before changing ownership
or protocol boundaries. Preserve historical plans, spikes, benchmarks and
retained evidence.

## Branch and worktree workflow

Keep the repository-root `main` worktree coordination-only. Create a short-lived
branch and dedicated sibling worktree before editing:

```bash
root=$PWD
worktree=../splinterm-worktrees/0039-binding-help
git fetch origin
git worktree add --no-track -b feat/0039-binding-help-search \
  "$worktree" origin/main
cd "$worktree"
```

Use `plan/…`, `feat/…`, `fix/…`, `docs/…`, or `release/…` names with one coherent
milestone per branch. Base 0.2 and general work on `origin/main`; base an
explicitly authorized 0.1 maintenance patch on `origin/maint/0.1`. Merge the
fix back to `maint/0.1`. Follow the [maintenance release merge procedure](docs/release-automation.md#merging-maintenance-releases)
before other work lands on `main`. One writer owns each branch and worktree.
Keep dependent or overlapping milestones serial. Read-only review may inspect the same worktree, while
intentionally concurrent writers require separate worktrees and explicit
approval under [`AGENTS.md`](AGENTS.md).

Open a pull request only after focused validation, actual-diff inspection,
`git diff --check`, and the independent review required by the owning plan.
With approval, publish the exact task branch with an upstream of the same name, then open the
pull request:

```bash
git push --set-upstream origin HEAD
```

Pull requests into `main` merge through the GitHub merge queue with the squash
method. The required `check` must pass on the pull request and again on the
queued merge group. The NixOS job runs on a pull request only when Nix,
packaging, Cargo manifest, toolchain, or CI workflow files change, and always
in the queue and on `main`. See
[Merge queue and Nix cache](docs/release-automation.md#merge-queue-and-nix-cache).
After the merge is verified:

```bash
cd "$root"
git worktree remove "$worktree"
# A verified squash merge does not make the branch tip an ancestor of main.
git branch -D feat/0039-binding-help-search
```

Do not publish releases from task branches. Release candidates and promotion
remain bound to reviewed commits on `main` for the active release line or
`maint/0.1` for the 0.1 maintenance line. Candidate construction and promotion
must be dispatched from the same authority branch.

## Remote agent delegation

Claude Code and Pi share the headless CLI in `tools/agents/remote`. Read
[`docs/agent-delegation.md`](docs/agent-delegation.md) for private host setup,
bounded tasks, durable job receipts, and recovery. Scouts/reviewers inspect source;
validator jobs run declared Cargo checks in an isolated build environment under
an explicitly configured restricted worker UID. Writing agents remain disabled.
VM testing stays coordinator-owned through the existing testbed tooling and its
explicit graphical approval boundary. Remote work retains the same branch,
approval, validation, and review requirements.

## Standard validation

Start in the task worktree with Git and Python 3.11 or newer. On NixOS,
run `nix develop` for the compiler, native libraries, test fonts, Node and
Python dependencies.

```bash
./dev check --plan
./dev check
```

The plan shows the checkout, branch, merge base with `origin/main`, committed
and local paths (including staged and untracked files) and exact commands.
It fetches nothing and runs no checks. Both sides of a rename count. Use
`--base origin/maint/0.1` for an approved maintenance fix. On failure, rerun
the printed command from the indicated worktree.

| Change | Local checks in addition to Git whitespace and release preflight |
| --- | --- |
| Rust source | Formatting, Clippy and serial tests for the changed crates, including daemon helpers where needed |
| Development tooling | Corresponding Python tests and ShellCheck for scripts linted by CI |
| Website | `npm run validate` in `site/`, with `npm ci` for missing, incomplete or outdated dependencies |
| Shared manifests, unknown paths or missing comparison base | Full local suite |

The full suite needs the Rust toolchain from [Cargo.toml](Cargo.toml),
Clippy, rustfmt, ShellCheck, `dbus-run-session`, the build libraries and test fonts used by
[CI](.github/workflows/ci.yml), Node 22+ with npm, and Python packages
`jsonschema`, `referencing`, `pillow` and `pytest`. The site install refreshes
when either package manifest is newer than npm's installed lockfile.
The command never launches a Window, installs a system package, deploys the
site or publishes work. The merge queue and release checks still apply.

While iterating, run the smallest relevant test directly.

```bash
cargo test -p PACKAGE TEST_FILTER -- --exact
cargo fmt --all --check
git diff --check
```

At a coherent Rust milestone, run `./dev check` and add strict workspace
linting if the plan only linted individual crates.

```bash
cargo clippy --locked --workspace --all-targets -- -D warnings
```

At an integration or release boundary use the full local suite once. It
includes workspace linting and serial unit, integration, example and
documentation tests.

```bash
./dev check --full
```

Serialized execution is required for suites that own process, socket, signal,
or service state. Before release-sensitive work, run the repository-owned cheap
preflight before compiling Rust:

```bash
python tools/release/release-doctor.py
```

It checks version and generated package metadata agreement, release
authority/workflow structure (including recovery and AUR authority), local
Markdown links, and prohibited private coordination paths. CI also executes
actionlint v1.7.7 from a pinned `rhysd/actionlint` image digest; local
installation is not required. Maintainers may add `--version X.Y.Z-…` to
validate the candidate tag, predecessor, and release-note range.

Foot 1.27.0 is retained as an optional historical differential, not release
authority. Its portable metadata and tooling can be checked independently with
`python tools/foot-oracle/check-provenance.py --portable`; Cargo dependency
changes do not require a Foot-provenance refresh. See
[ADR 0013](docs/adr/0013-splinterm-owned-renderer-acceptance.md).
Release automation changes should also run the focused helper and
executable-workflow policy tests:

```bash
python -m unittest \
  tools/release/test_promote_release.py \
  tools/release/test_promote_release_workflow.py \
  tools/release/test_recover_release_workflow.py \
  tools/release/test_distribute_aur.py \
  tools/release/test_distribute_aur_workflow.py
```

Publication recovery and AUR distribution are protected manual workflows, not
routine CI commands. Do not dispatch them while validating a change. Their exact
inputs, immutable state rules, Environment requirements, and credential scope
are documented in [`docs/release-automation.md`](docs/release-automation.md).

A clean package build after this complete pass should normally
use `tools/package/build-local-package.sh --no-check`; omit `--no-check` only
when the package build itself is the selected complete test boundary. This
avoids compiling and running the same workspace suite twice.

Documentation or packaging changes also use:

```bash
desktop-file-validate dist/applications/com.oldjobobo.splinterm.desktop
desktop-file-validate dist/applications/com.oldjobobo.splinterm.remotes.desktop
appstreamcli validate --no-net dist/metainfo/com.oldjobobo.splinterm.metainfo.xml
(cd packaging && makepkg --printsrcinfo -p PKGBUILD >/dev/null)
(
  cd site
  npm run validate
)
```

## Isolated daemon and client development

Keep routine source work separate from the packaged production daemon.
`./splinterm-test` builds from its own checkout and runs the binaries reported
by Cargo. A private directory per checkout under `$XDG_RUNTIME_DIR` (fallback
`/tmp`) holds the daemon socket, logs, state and configuration. The helper
ignores the caller's Splinterm socket, policy, remote profiles and configuration paths.

```bash
./splinterm-test          # build, start/reuse the isolated daemon, open a client
./splinterm-test restart  # rebuild and restart after daemon/protocol changes
./splinterm-test ping     # build and verify the isolated daemon
./splinterm-test stop     # stop the exact isolated daemon
```

The default profile is `release`. Select `SPLINTERM_TEST_PROFILE=debug` for
local debugging. The VM may override the checkout with `SPLINTERM_REPO`.
`SPLINTERM_TEST_RUNTIME` selects a dedicated private directory (mode `0700`,
empty on first use) that belongs to one checkout. Stopping its daemon leaves
its test state for the next run. Obtain graphical approval before `launch` or
`restart`.

For custom harnesses, create a unique short temporary root and set at least
`SPLINTERM_SOCKET`, `XDG_STATE_HOME`, and `SPLINTERM_CONFIG` for every daemon and
client process. Record exact PIDs/paths and clean only the namespace the harness
created. Do not point development clients at production topology.

The daemon owns child shells. Stopping it ends those processes. Never run
`splinterm reset`, terminate a production daemon, replace `/usr/bin` binaries, or
install a package as an incidental test step.

## Focused test areas

- Rust package/unit/integration tests: `cargo test -p PACKAGE ...`
- Serialized daemon end-to-end:
  `cargo test -p splinterd --test end_to_end -- --test-threads=1`
- Dojo picker/reference client:
  `python -m pytest -q tools/automation/test_dojo_picker.py`
- Public contract fixtures:
  `python tools/automation/validate-contract-fixtures.py`
- Benchmark harness tests:
  `python -m pytest -q tools/benchmark/test_benchmark.py`

Use the exact commands named by the accepted plan that owns a changed subsystem.
Do not broaden tolerances or regenerate accepted references silently.

## Optional Foot differential and provenance

Foot 1.27.0 commit
`3c5b584b0eafa772eb4376fb6eaf6643399e190e` is the pinned historical
differential. Splinterm-owned tests and adopted fixtures are release authority
under [ADR 0013](docs/adr/0013-splinterm-owned-renderer-acceptance.md). The
canonical checkout and accepted comparison images remain read-only. Do not
modify the checkout, translate comparison images, broadly widen pixel or
semantic tolerances, or regenerate references without an explicit reviewed
plan.

Oracle tooling and provenance live under [`tools/foot-oracle/`](tools/foot-oracle/).
Start with its README and verify provenance before comparison work:

```bash
python tools/foot-oracle/check-provenance.py
python -m pytest -q tools/foot-oracle/test_*.py
```

Run only the bounded oracle command appropriate to the changed behavior. Keep
exact environment, font, scale, source commit, command, and result metadata with
new evidence.

When adapting code from Foot or another project, verify license compatibility,
preserve required notices, annotate translated source where the project pattern
requires it, and update [`THIRD_PARTY.md`](THIRD_PARTY.md) with exact provenance.

## Benchmarks

Benchmark runners and schemas live under [`tools/benchmark/`](tools/benchmark/);
performance analysis helpers live under `tools/performance/`. Validate harnesses
before trusting product results:

```bash
python -m pytest -q tools/benchmark/test_benchmark.py
python tools/benchmark/run.py --help
```

Use release binaries for product comparisons, preserve host/software manifests,
and keep workload, warmup, sample count, cleanup, and schema fixed. A benchmark
failure is evidence to diagnose, not permission to shrink the workload, widen a
gate, or delete an unfavorable result. Graphical benchmark runners are subject to
the graphical-test rules below.

## Fuzzing

Fuzz targets require the `cargo-fuzz` toolchain and belong to explicit accepted
boundaries. List targets before running one:

```bash
cargo +nightly fuzz list
```

Use a bounded duration and retain target, source identity, sanitizer/toolchain,
execution count, and findings. A typical accepted-plan invocation is:

```bash
cargo +nightly fuzz run terminal-advance -- -max_total_time=60
```

Do not claim fuzz coverage for code paths the target does not reach. Diagnose a
crash or timeout before retrying, minimize retained reproducers without changing
the failure, and never discard a corpus/finding to make a gate pass.

## Omarchy VM testbed

Maintainers must run Splinterm graphical smokes, matrices, captures, benchmarks,
and packaged acceptance in the persistent Omarchy VM over SSH by default. Host
graphical testing is an explicitly approved exception, not a fallback chosen for
convenience. Copy the example settings, then record the VM's independently
verified SSH host key in a dedicated known-hosts file:

```bash
cp tools/testbed/omarchy-vm.env.example .splinterm-testbed.env
$EDITOR .splinterm-testbed.env
tools/testbed/omarchy-vm.sh status
tools/testbed/omarchy-vm.sh bootstrap
tools/testbed/omarchy-vm.sh check
```

The settings file is ignored by Git. The runner pins the configured host-key
file and requires a Bash-login Omarchy guest. Its destructive sync destination
is restricted to `/home/<user>/Projects/splinterm-testbed[-suffix]`; existing
symlink destinations are rejected. It mirrors the current worktree there while
excluding host build artifacts, Git metadata, private Pi state, local environment
files, and retained benchmark results. `cargo ARGS...` runs a focused Cargo
command after syncing; `ping`
checks an isolated development daemon. When a local QMP socket is configured,
`qmp status`, `qmp type TEXT`, `qmp key QCODE`, `qmp move X Y WIDTH HEIGHT`, and
`qmp click BUTTON` provide bounded guest-only input without focusing the host
QEMU Window. The QMP helper caps typed text at 4 KiB and inbound frames at 1 MiB,
and rejects unsupported text, unterminated frames, and out-of-range pointer
coordinates rather than guessing. `desktop-exec COMMAND...` runs guest-native
Wayland tools such as `wtype`, `grim`, and exact-target `hyprctl` commands with
the active guest compositor identity discovered at execution time. When the
guest has its owner-only `ydotoold` user service enabled, `input ARGS...` routes
keyboard and pointer events through the guest's private runtime socket and
`uinput`; this remains usable while QEMU/SDL lacks host focus and is the preferred
interactive test path. QMP remains useful for VM status and low-level fallback.

`launch` maps a development Window only on the guest Wayland desktop and writes
its client log below the guest's private `splinterm-test` runtime directory. It
still counts as graphical testing: obtain approval for the bounded sequence
below before using `launch`, capture, or input commands. `stop` tears down the
isolated guest daemon and its attached test client.

Packaged acceptance uses a separate clean-commit path:

```bash
tools/testbed/omarchy-vm.sh package-build
tools/testbed/omarchy-vm.sh package-status
tools/testbed/omarchy-vm.sh package-install --confirm-guest-install
# After graphical approval:
tools/testbed/omarchy-vm.sh package-launch
tools/testbed/omarchy-vm.sh package-stop
```

`package-build` refuses tracked or untracked package-input changes, transfers a
Git bundle for exact `HEAD`, and builds inside an isolated guest package checkout.
`package-install` requires the explicit confirmation argument, rejects shadowing
clients, and preserves rollback copies before replacing an existing guest
package. It never installs on the workstation. `package-launch` runs the exact
Pacman-owned `/usr/bin/splinterm` and adjacent `/usr/bin/splinterd` with private
guest socket, state, and config paths; `package-stop` removes only that isolated
runtime. This is the trusted-UI path for packaged graphical acceptance.

Packaged sessions have a few bounded helpers:

```bash
# Seed a private config file (read from stdin) for later launches; a live
# session owned by this checkout also receives it immediately.
tools/testbed/omarchy-vm.sh package-config splinterm/config.ini <config.ini
tools/testbed/omarchy-vm.sh package-config --clear
# After graphical approval: add or close one more guarded Window (ids 1-4).
tools/testbed/omarchy-vm.sh package-launch-extra launch --picker
tools/testbed/omarchy-vm.sh package-close-extra 1
# Build the invalid live-font candidate; --install points the live session at it.
tools/testbed/omarchy-vm.sh font-fixture invalid-candidate --install
```

`package-config` accepts only ASCII `splinterm/…` and `fontconfig/…` paths of at
most 64 KiB, and live files are replaced atomically. An additional Window must
join the guarded session's workspace beside its owner Window, and closing it
stops only processes carrying its own launch token and private socket. Extra
Windows may close in any order; the last one to close restores the focus and
cursor from before the first one opened. `font-fixture` makes Fontconfig resolve
`monospace` to a cached face whose bytes are no longer a font
(`tools/testbed/font-fixture.py`), so the live font watcher must reject the
candidate and keep the last valid font. The tool verifies this as the packaged
session sees it: `FONTCONFIG_FILE` unset and a private `XDG_CONFIG_HOME`, so the
guest user's own Omarchy font choice cannot interfere. Install it only after
launch: startup instead falls back to the documented JetBrains default.
Each build goes into a fresh directory, so rebuilding never touches the fixture a
live `fonts.conf` names, and older unreferenced builds are pruned.
`package-stop` also removes the fixtures; the config seed is kept until
`package-config --clear`.

`bootstrap` installs Rust and the guest-only ydotool user service. Development
launches never install a Splinterm binary or change Omarchy, Hyprland, terminal,
or default-terminal configuration.

## Graphical test guardrails

Graphical testing requires separate explicit approval for the complete bounded
sequence. Non-graphical implementation authorization does not imply permission
to map, focus, move, resize, capture, or send input to a Window.

Approved tests must:

- use an isolated guest test Window on guest workspace 8 / `Virtual-1` unless
  the user explicitly approves a host exception or names an existing guest
  Window for the bounded sequence;
- record the guest target address, PID, workspace, monitor, geometry, original
  focus, cursor, scale, and transform before input;
- target the exact fresh guest address and abort if identity, focus, placement,
  or cleanup differs;
- use private guest daemon/socket/state/config paths and development binaries,
  or the runner's reviewed packaged-acceptance path when installed identity is
  part of the test;
- run one guarded guest smoke before any approved matrix;
- preserve unrelated guest Windows and processes and every workstation Window;
  and
- restore guest focus, cursor, monitor state, workspace, processes, and private
  paths, leaving the guest test workspace empty after every case.

Watching the QEMU viewer does not authorize focusing, moving, resizing, or
sending host input to that Window. Prefer guest-native `input`; use bounded QMP
input only as a fallback. Do not close a pre-existing guest Window, terminate its
shell/daemon, enter commands into it, or manipulate production topology unless
that exact action was separately approved. A failed expensive or graphical
command must be diagnosed before a bounded retry.

Host graphical testing requires a separately approved complete exception
sequence. The request must identify the host target, permitted focus/input,
smoke, matrix, and cleanup; existing workspace 8 / DP-2 no-focus isolation rules
remain in force unless the user explicitly names an active host Window.

## Packaging and installation

`./install.sh` packages a clean committed `HEAD`; it cannot install uncommitted
work. Building is not authorization to replace a Pacman-owned binary. Read
[`docs/packaging.md`](docs/packaging.md) before package work.

For local source packaging without installation:

```bash
tools/package/build-local-package.sh
```

Publishing, pushing, release creation, system installation, and `/usr/bin`
replacement require the authority appropriate to those actions.

## Review and evidence

At a coherent milestone:

1. run focused tests and the required non-graphical boundary;
2. inspect the actual diff and cleanup/error paths;
3. retain exact commands and outputs required by the owning plan;
4. run `git diff --check`; and
5. obtain the independent reviews required by that plan.

Do not claim a milestone complete without recorded validation and recorded
review. Keep generated evidence body-free where security contracts require it;
terminal content must not leak into audit, trace, or machine-contract artifacts.
