"""Plan or run the local, non-graphical checks for a Splinterm worktree."""

import argparse
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
SUITES = ("agents", "automation", "mcp", "package", "release", "testbed")
SHELL_SCRIPTS = (
    "dev",
    "install.sh",
    "tools/package/build-local-package.sh",
    "tools/package/upgrade-local-package.sh",
    "tools/testbed/omarchy-vm.sh",
    "tools/agents/provision-arch-worker.sh",
)


def git(*args: str) -> str:
    return os.fsdecode(subprocess.check_output(["git", *args], cwd=ROOT)).rstrip("\n")


def changes(base: str) -> tuple[str, list[str]]:
    # Resolve the ref to an object ID before passing it to diff. Do not fetch or
    # silently compare just the working tree when the requested base is absent.
    try:
        tip = git("rev-parse", "--verify", "--quiet", "--end-of-options", base + "^{commit}")
        start = git("merge-base", "HEAD", tip)
    except subprocess.CalledProcessError:
        start = ""
    diff = ("diff", "--no-renames", "--name-only", "-z")
    paths = set(git("ls-files", "--others", "--exclude-standard", "-z").split("\0"))
    paths.update(git(*diff).split("\0"))
    paths.update(git(*diff, "--cached").split("\0"))
    if start:
        paths.update(git(*diff, start, "HEAD").split("\0"))
    return start, sorted(paths - {""})


def checks(paths: list[str], start: str, full: bool) -> list[list[str]]:
    members = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["members"]
    packages, suites = set(), set()
    dev = site = contracts = False
    for path in paths:
        parts = path.split("/")
        if path in {"dev", "tools/dev.py", "tools/test_dev.py"}:
            dev = True
        elif path == "install.sh":
            suites.add("package")
        elif path in {"splinterm-test", "AGENTS.md", "CONTRIBUTING.md"}:
            suites.add("testbed")
        elif path.startswith("site/"):
            site = True
        elif (path.startswith("docs/") and path.endswith(".md")) or path in {
            "README.md",
            "GLOSSARY.md",
        }:
            continue  # release-doctor checks local Markdown links
        elif path.startswith("crates/") and "/".join(parts[:2]) in members and path.endswith(".rs"):
            packages.add(parts[1])
        elif (
            path.startswith(("tools/benchmark/", "tools/foot-oracle/"))
            or path == "tools/automation/validate-contract-fixtures.py"
        ):
            contracts = True
        elif path.startswith("tools/") and parts[1] in SUITES:
            suites.add(parts[1])
        else:
            # Shared manifests, CI, unclassified inputs and deleted crates.
            full = True

    commands = [
        ["git", "diff", "--check", start or "HEAD", "--"],
        ["git", "diff", "--cached", "--check"],
        ["python3", "tools/release/release-doctor.py", "--worktree"],
    ]
    scripts = [script for script in SHELL_SCRIPTS if full or script in paths]
    if scripts:
        commands.append(["shellcheck", *scripts])
    if full or dev:
        commands.append(["python3", "-m", "unittest", "tools/test_dev.py"])
    for suite in SUITES:
        if full or suite in suites:
            directory = "tools/mcp/tests" if suite == "mcp" else "tools/" + suite
            commands.append(["python3", "-m", "unittest", "discover", "-s", directory])
    if full or contracts:
        commands.extend(
            [
                ["python3", "tools/benchmark/generate-semantic-fixture-vectors.py", "--check"],
                ["python3", "tools/foot-oracle/validate-fixtures.py"],
                ["python3", "tools/automation/validate-contract-fixtures.py"],
                [
                    "python3",
                    "-m",
                    "pytest",
                    "-q",
                    "tools/benchmark/test_benchmark.py",
                    "tools/foot-oracle/test_run_final_buffer_comparison.py",
                ],
            ]
        )
    if full or site:
        # An interrupted npm ci can leave a populated but unusable directory.
        installed = ROOT / "site/node_modules/.package-lock.json"
        manifests = [ROOT / "site/package.json", ROOT / "site/package-lock.json"]
        if (
            not installed.is_file()
            or not (ROOT / "site/node_modules/.bin/astro").is_file()
            or any(
                not path.is_file() or path.stat().st_mtime_ns > installed.stat().st_mtime_ns
                for path in manifests
            )
        ):
            commands.append(["npm", "--prefix", "site", "ci", "--no-audit", "--no-fund"])
        commands.append(["npm", "--prefix", "site", "run", "validate"])
    if full or packages:
        selection = (
            ["--workspace"] if full else [arg for pkg in sorted(packages) for arg in ("-p", pkg)]
        )
        if not full and "splinterd" in packages:
            # Its standalone handoff targets depend on a feature normally
            # selected by the client's workspace dev-dependency.
            selection.extend(["--features", "splinterd/integration-test"])
        commands.append(["cargo", "fmt", "--all", "--check"])
        commands.append(
            ["cargo", "clippy", "--locked", *selection, "--all-targets", "--", "-D", "warnings"]
        )
        # Cargo's default builds examples without running their unit tests.
        # --all-targets includes those tests but leaves out the doctests.
        test = ["cargo", "test", "--locked", *selection]
        targets = [*test, "--all-targets", "--", "--test-threads=1"]
        if full or "splinterd" in packages:
            # As in CI, exercise the runtime-stop stage on a private bus.
            targets = ["env", "SPLINTERD_REQUIRE_SESSION_BUS=1", *targets]
            commands.append(
                [
                    "cargo",
                    "build",
                    "--locked",
                    "-p",
                    "splinterm-pty",
                    "--bin",
                    "splinterm-pty-child",
                    "-p",
                    "splinterm-relay",
                    "--bin",
                    "splinterm-relay",
                ]
            )
        commands.append(targets)
        commands.append([*test, "--doc", "--", "--test-threads=1"])
    return commands


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, prog="./dev")
    check = parser.add_subparsers(required=True).add_parser(
        "check", help="check the current change"
    )
    check.add_argument("--plan", action="store_true", help="print commands without executing them")
    check.add_argument("--full", action="store_true", help="run all local checks")
    check.add_argument(
        "--base", default="origin/main", help="compare with this ref (default origin/main)"
    )
    args = parser.parse_args()
    if Path(git("rev-parse", "--show-toplevel")).resolve() != ROOT:
        sys.exit("dev check: Git selected a different checkout. Check GIT_DIR and GIT_WORK_TREE.")
    branch = git("branch", "--show-current") or "detached"
    start, paths = changes(args.base)
    print(f"Checkout {ROOT}  ({branch} at {git('rev-parse', '--short', 'HEAD')})")
    if start:
        print(f"Merge base with {args.base}  {start[:12]}")
    else:
        print(f"No common base with {args.base}. Selecting all local checks.")
    print(f"Changed files ({len(paths)})")
    if not paths and start and not args.full:
        print("No changes detected. Only preflight checks selected. Use --full for the full suite.")
    for path in paths:
        print(" ", shlex.quote(path))
    # Git hooks may supply an alternate index. Inspect it here, but never
    # redirect a test fixture's Git operations out of its own temporary repo.
    child_env = os.environ.copy()
    for key in git("rev-parse", "--local-env-vars").splitlines():
        child_env.pop(key, None)
    for command in checks(paths, start, args.full or not start):
        display = shlex.join(command)
        print("+", display, flush=True)
        if not args.plan:
            env = None if command[0] == "git" else child_env
            result = subprocess.run(command, cwd=ROOT, env=env)
            if result.returncode:
                print(f"Failed. Re-run from {ROOT} with\n{display}", file=sys.stderr)
                return result.returncode if result.returncode > 0 else 128 - result.returncode
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, subprocess.CalledProcessError, tomllib.TOMLDecodeError) as error:
        sys.exit(f"dev check: {error}")
