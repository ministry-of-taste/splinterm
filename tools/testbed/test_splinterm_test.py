"""Exercise the development launcher without Cargo, a real daemon or a display."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


def executable(path: Path, body: str) -> None:
    path.write_text("#!/usr/bin/env python3\n" + body)
    path.chmod(0o755)


class DevelopmentLauncherTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.a = self.root / "checkout A"
        self.b = self.root / "checkout B"
        self.runtime = self.root / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.env = {
            "PATH": f"{self.root}:{os.environ['PATH']}",
            "HOME": str(self.root),
            "XDG_RUNTIME_DIR": str(self.runtime),
            "XDG_STATE_HOME": "/ordinary/state",
            "XDG_CONFIG_HOME": "/ordinary/config",
            "SPLINTERM_SOCKET": "/ordinary/daemon.sock",
            "SPLINTERM_CONFIG": "/ordinary/config.ini",
            "SPLINTERM_POLICY": "/ordinary/policy.json",
            "SPLINTERM_REMOTES": "/ordinary/remotes.toml",
        }
        executable(self.root / "pkg-config", "raise SystemExit(0)")
        executable(
            self.root / "cargo",
            """
import json, sys
from pathlib import Path
assert sys.argv[1] == "build"
Path("build.json").write_text(json.dumps(sys.argv))
for name in ["splinterm", "splinterd", "splinterm-pty-child"]:
    print(json.dumps({"reason": "compiler-artifact", "target": {"name": name},
                      "executable": str(Path.cwd() / "custom output" / name)}))
""",
        )
        for repo in self.a, self.b:
            bins = repo / "custom output"
            bins.mkdir(parents=True)
            shutil.copy(ROOT / "splinterm-test", repo)
            executable(
                bins / "splinterm",
                """
import json, os, sys
assert sys.argv[1:] == ["ping"]
print(json.dumps(dict(os.environ, cwd=os.getcwd())))
""",
            )

    def invoke(self, repo, action="ping", *, success=True, **env):
        result = subprocess.run(
            [repo / "splinterm-test", action],
            cwd=self.root,
            env=self.env | env,
            capture_output=True,
            text=True,
            timeout=12,
        )
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return result.stdout if success else result.stderr

    def test_checkout_scopes_build_socket_state_and_configuration(self):
        alias = self.root / "alias"
        alias.mkdir()
        (alias / "splinterm-test").symlink_to(self.a / "splinterm-test")
        a = json.loads(self.invoke(alias))
        b = json.loads(
            self.invoke(self.a, SPLINTERM_REPO=str(self.b), SPLINTERM_TEST_PROFILE="debug")
        )
        self.assertIn("--release", json.loads((self.a / "build.json").read_text()))
        self.assertNotIn("--release", json.loads((self.b / "build.json").read_text()))
        self.assertNotEqual(a["SPLINTERM_SOCKET"], b["SPLINTERM_SOCKET"])
        for repo, env in [(self.a, a), (self.b, b)]:
            self.assertEqual(env["cwd"], str(repo))
            runtime = Path(env["SPLINTERM_SOCKET"]).parent
            self.assertEqual(runtime.parent, self.runtime)
            self.assertEqual(runtime.stat().st_mode & 0o777, 0o700)
            for key in "XDG_STATE_HOME", "XDG_CONFIG_HOME", "SPLINTERM_CONFIG":
                self.assertTrue(Path(env[key]).is_relative_to(runtime))
            self.assertNotIn("SPLINTERM_POLICY", env)
            self.assertNotIn("SPLINTERM_REMOTES", env)

    def test_stop_only_signals_this_checkouts_daemon(self):
        # A copied shell has the same process and executable name as the daemon.
        daemon = self.root / "splinterd"
        shutil.copy("/bin/sh", daemon)
        fifo = self.root / "block"
        os.mkfifo(fifo)

        def start(repo):
            env = json.loads(self.invoke(repo))
            env["SPLINTERM_ENABLE_DEV_ATTACH"] = "1"
            process = subprocess.Popen([daemon, "-c", 'read -r line < "$1"', "sh", fifo], env=env)
            self.addCleanup(process.wait, timeout=2)
            self.addCleanup(process.kill)
            return process

        first, second = start(self.a), start(self.b)
        self.invoke(self.a, "stop")
        self.assertLess(first.wait(timeout=2), 0)
        self.assertIsNone(second.poll())
        self.invoke(self.b, "stop")
        self.assertLess(second.wait(timeout=2), 0)

    def test_incomplete_build_never_runs_a_previous_binary(self):
        stale = self.a / "target/release/splinterm"
        stale.parent.mkdir(parents=True)
        executable(stale, 'raise SystemExit("stale binary ran")')
        executable(self.root / "cargo", 'print(\'{"reason":"build-finished","success":true}\')')
        self.assertIn("did not report", self.invoke(self.a, success=False))

    def test_runtime_override_cannot_cross_checkouts_or_follow_symlinks(self):
        chosen = self.root / "custom"
        env = {"SPLINTERM_TEST_RUNTIME": str(chosen)}
        self.assertEqual(
            Path(json.loads(self.invoke(self.a, **env))["SPLINTERM_SOCKET"]).parent, chosen
        )
        self.assertIn("another checkout", self.invoke(self.b, "stop", success=False, **env))
        link = self.root / "link"
        link.symlink_to(chosen)
        for unsafe in (link, self.runtime, self.runtime / "splinterm"):
            with self.subTest(unsafe=unsafe):
                self.invoke(self.a, "stop", success=False, SPLINTERM_TEST_RUNTIME=str(unsafe))

    def test_stop_preserves_unrelated_files_in_a_runtime_override(self):
        chosen = self.root / "custom"
        chosen.mkdir(mode=0o700)
        other = chosen / "splinterd.sock"
        other.write_text("unrelated")
        env = {"SPLINTERM_TEST_RUNTIME": str(chosen)}
        self.assertIn("empty directory", self.invoke(self.a, "stop", success=False, **env))
        self.assertEqual(list(chosen.iterdir()), [other])
        self.assertEqual(other.read_text(), "unrelated")
        other.unlink()
        self.invoke(self.a, **env)
        other.write_text("still unrelated")
        self.assertIn("Unix socket", self.invoke(self.a, "stop", success=False, **env))
        self.assertEqual(other.read_text(), "still unrelated")
