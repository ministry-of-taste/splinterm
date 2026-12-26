"""Exercise ./dev check against real Git changes without running the selected suites."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class DevCheckTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.repo = Path(temporary.name) / "test repo"
        self.repo.mkdir()
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        self.git("init", "-q", "-b", "feature")
        self.write(
            "Cargo.toml", '[workspace]\nmembers = ["crates/splinterd", "crates/splinterm-core"]\n'
        )
        self.write("crates/splinterd/src/main.rs")
        self.write("README.md")
        self.write("tools/release/release-doctor.py", 'open("ran", "w").close()\n')
        shutil.copy(ROOT / "dev", self.repo)
        shutil.copy(ROOT / "tools/dev.py", self.repo / "tools")
        self.git("add", ".")
        self.git("commit", "-qm", "base")
        self.git("update-ref", "refs/remotes/origin/main", "HEAD")

    def git(self, *args):
        subprocess.run(
            ["git", "-c", "user.name=Test", "-c", "user.email=test@example.org", *args],
            cwd=self.repo,
            env=self.env,
            check=True,
        )

    def write(self, name, content="sample\n"):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def check(self, *args, code=0):
        result = subprocess.run(
            [self.repo / "dev", "check", *args],
            text=True,
            capture_output=True,
            cwd=self.repo.parent,
            env=self.env,
            timeout=10,
        )
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        return result.stdout + result.stderr

    def test_plan_includes_commits_index_worktree_and_untracked_files(self):
        self.write("docs/new page.md")
        self.git("add", "docs")
        self.git("commit", "-qm", "document")
        self.git("mv", "crates/splinterd/src/main.rs", "docs/moved.md")
        self.write("README.md", "new\n")
        self.write("crates/splinterm-core/src/lib.rs")
        self.write("site/a\nb.md")
        plan = self.check("--plan")
        self.assertIn(f"Checkout {self.repo}  (feature at ", plan)
        for path in (
            "docs/new page.md",
            "crates/splinterd/src/main.rs",
            "docs/moved.md",
            "README.md",
            "crates/splinterm-core/src/lib.rs",
            "site/a\nb.md",
        ):
            self.assertIn(path, plan)
        self.assertIn("npm --prefix site run validate", plan)
        self.assertIn("cargo test --locked -p splinterd -p splinterm-core", plan)
        self.assertIn(
            "--features splinterd/integration-test --all-targets -- --test-threads=1", plan
        )
        self.assertIn("--features splinterd/integration-test --doc -- --test-threads=1", plan)
        self.assertIn("SPLINTERD_REQUIRE_SESSION_BUS=1 cargo test", plan)
        self.assertIn("--bin splinterm-pty-child", plan)
        self.assertIn("--bin splinterm-relay", plan)
        self.assertNotIn("--workspace", plan)
        self.assertNotIn("docs/new page.md", self.check("--plan", "--base", "HEAD"))
        self.assertFalse((self.repo / "ran").exists())

    def test_simple_docs_run_from_the_correct_checkout(self):
        self.write("README.md", "updated\n")
        output = self.check()
        self.assertTrue((self.repo / "ran").exists())
        self.assertIn("release-doctor.py", output)
        self.assertNotIn("cargo", output)
        self.assertNotIn("npm", output)

    def test_git_hook_index_is_checked_but_not_inherited_by_test_repositories(self):
        self.env.update(
            GIT_DIR=str(self.repo / ".git"),
            GIT_WORK_TREE=str(self.repo),
            GIT_INDEX_FILE=str(self.repo.parent / "hook.index"),
        )
        self.git("read-tree", "HEAD")
        self.git("update-index", "--chmod=+x", "README.md")
        self.write(
            "tools/testbed/test_environment.py",
            """import os, unittest

class PrivateRepo(unittest.TestCase):
    def test_environment(self):
        for key in ('GIT_DIR', 'GIT_WORK_TREE', 'GIT_INDEX_FILE'):
            self.assertNotIn(key, os.environ)
""",
        )
        output = self.check()
        self.assertIn("README.md", output)
        self.assertIn("discover -s tools/testbed", output)
        self.env["GIT_WORK_TREE"] = str(self.repo.parent)
        self.assertIn("different checkout", self.check(code=1))

    def test_clean_tree_and_script_only_plans(self):
        self.assertIn("No changes detected", self.check("--plan"))
        self.write("install.sh")
        plan = self.check("--plan")
        self.assertIn("+ shellcheck install.sh\n", plan)
        self.assertIn("discover -s tools/package", plan)
        self.assertNotIn("cargo", plan)
        self.assertNotIn("npm", plan)
        self.assertNotIn("+ ./install.sh", plan)

    def test_site_and_tool_changes_do_not_require_rust(self):
        self.write("site/guide.md")
        self.write("tools/agents/remote.py")
        self.write("splinterm-test")
        plan = self.check("--plan")
        self.assertIn("npm --prefix site ci", plan)
        self.assertIn("npm --prefix site run validate", plan)
        self.assertIn("discover -s tools/agents", plan)
        self.assertIn("discover -s tools/testbed", plan)
        self.assertNotIn("cargo", plan)
        self.assertNotIn("deploy", plan)
        self.write("site/package.json")
        self.write("site/package-lock.json")
        self.write("site/node_modules/.bin/astro")
        self.assertIn("npm --prefix site ci", self.check("--plan"))
        self.write("site/node_modules/.package-lock.json")
        self.assertNotIn("npm --prefix site ci", self.check("--plan"))
        os.utime(self.repo / "site/node_modules/.package-lock.json", (1, 1))
        self.assertIn("npm --prefix site ci", self.check("--plan"))

    def test_harness_changes_include_their_own_unit_tests_without_rust_or_site(self):
        for area in ("benchmark", "foot-oracle", "image-spike"):
            with self.subTest(area=area):
                path = f"tools/{area}/test_helper.py"
                self.write(path)
                plan = self.check("--plan")
                (self.repo / path).unlink()
                self.assertIn(
                    "+ python3 -m pytest -q tools/benchmark tools/foot-oracle tools/image-spike",
                    plan,
                )
                self.assertNotIn("cargo", plan)
                self.assertNotIn("npm", plan)

    def test_unknown_paths_and_missing_history_select_full_checks(self):
        for options in (["--full"], ["--base", "absent"]):
            self.assertIn("cargo test --locked --workspace", self.check("--plan", *options))
        self.write("unclassified")
        plan = self.check("--plan")
        for expected in (
            "cargo test --locked --workspace --all-targets -- --test-threads=1",
            "cargo test --locked --workspace --doc -- --test-threads=1",
            "cargo clippy",
            "shellcheck dev install.sh",
            "tools/test_dev.py",
            "discover -s tools/release",
            "validate-contract-fixtures.py",
            "pytest -q tools/benchmark tools/foot-oracle tools/image-spike",
            "site run validate",
        ):
            self.assertIn(expected, plan)
        for command in plan.splitlines():
            if command.startswith("+ shellcheck "):
                continue  # Linting the VM runner never executes it.
            for forbidden in ("omarchy-vm.sh", "deploy", "git push", "./splinterm-test launch"):
                self.assertNotIn(forbidden, command)

    def test_failure_preserves_status_prints_command_and_stops(self):
        self.write("tools/release/release-doctor.py", "raise SystemExit(37)\n")
        output = self.check(code=37)
        self.assertIn("Re-run", output)
        self.assertIn("python3 tools/release/release-doctor.py", output)
        self.assertNotIn("unittest discover", output)
