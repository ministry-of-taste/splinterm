from __future__ import annotations

import importlib.util
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/release/release-doctor.py"
SPEC = importlib.util.spec_from_file_location("release_doctor", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class ReleaseDoctorTests(unittest.TestCase):
    def test_checked_in_release_state_is_consistent(self) -> None:
        self.assertEqual(MODULE.diagnose(ROOT, generated=False), [])

    def test_versions_detect_split_recipe_drift(self) -> None:
        with tempfile.TemporaryDirectory() as value:
            root = Path(value)
            (root / "Cargo.toml").write_text(
                '[workspace.package]\nversion = "1.2.3-alpha4"\n', encoding="utf-8"
            )
            for relative, version in (
                ("packaging/PKGBUILD", "1.2.3alpha4"),
                ("packaging/aur/PKGBUILD", "1.2.3alpha4\n_upstream_ver=1.2.3-alpha4"),
                ("packaging/aur-bin/PKGBUILD", "1.2.3alpha3"),
            ):
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f"pkgver={version}\n", encoding="utf-8")
            self.assertTrue(any("aur-bin" in error for error in MODULE.check_versions(root)))

    def test_versions_detect_rpm_and_debian_drift(self) -> None:
        with tempfile.TemporaryDirectory() as value:
            root = Path(value)
            (root / "Cargo.toml").write_text(
                '[workspace.package]\nversion = "0.4.0-rc.1"\n', encoding="utf-8"
            )
            for relative, version in (
                ("packaging/PKGBUILD", "0.4.0rc.1"),
                ("packaging/aur/PKGBUILD", "0.4.0rc.1\n_upstream_ver=0.4.0-rc.1"),
                ("packaging/aur-bin/PKGBUILD", "0.4.0rc.1"),
            ):
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f"pkgver={version}\n", encoding="utf-8")
            (root / "packaging/rpm").mkdir(parents=True)
            (root / "packaging/rpm/splinterm.spec").write_text(
                "%global upstream_version 0.4.0~rc.1\nName: splinterm\nVersion: 0.4.0~rc.1\n",
                encoding="utf-8",
            )
            (root / "packaging/debian").mkdir(parents=True)
            (root / "packaging/debian/changelog").write_text(
                "splinterm (0.3.0-1) unstable; urgency=medium\n", encoding="utf-8"
            )
            errors = MODULE.check_versions(root)
            self.assertTrue(
                any("upstream_version" in error for error in errors), errors
            )
            self.assertTrue(any("debian/changelog" in error for error in errors), errors)
            (root / "packaging/rpm/splinterm.spec").write_text(
                "%global upstream_version 0.4.0-rc.1\nName: splinterm\nVersion: 0.4.0~rc.1\n",
                encoding="utf-8",
            )
            (root / "packaging/debian/changelog").write_text(
                "splinterm (0.4.0~rc.1-1) unstable; urgency=medium\n", encoding="utf-8"
            )
            self.assertEqual(MODULE.check_versions(root), [])

    def test_release_doctor_has_no_external_oracle_gate(self) -> None:
        source = SCRIPT.read_text(encoding="utf-8")
        self.assertNotIn("def check_provenance", source)
        self.assertNotIn("check_provenance(root)", source)

    def test_workflow_policy_keeps_foot_out_of_release_authority(self) -> None:
        with tempfile.TemporaryDirectory() as value:
            root = Path(value)
            shutil.copytree(ROOT / ".github", root / ".github")
            self.assertEqual(MODULE.check_workflows(root), [])

            ci = root / ".github/workflows/ci.yml"
            ci.write_text(
                ci.read_text(encoding="utf-8")
                + "\n  foot-reference:\n"
                + "    runs-on: ubuntu-latest\n"
                + "    steps:\n"
                + "      - run: python tools/foot-oracle/check-provenance.py --portable\n",
                encoding="utf-8",
            )
            self.assertTrue(
                any(
                    "historical Foot advisory tooling" in error
                    for error in MODULE.check_workflows(root)
                )
            )

    def test_workflow_policy_rejects_self_hosted_runner_in_release_ci(self) -> None:
        with tempfile.TemporaryDirectory() as value:
            root = Path(value)
            shutil.copytree(ROOT / ".github", root / ".github")
            ci = root / ".github/workflows/ci.yml"
            ci.write_text(
                ci.read_text(encoding="utf-8")
                + "\n  oracle:\n    runs-on: [self-hosted, linux, x64, splinterm-oracle]\n",
                encoding="utf-8",
            )
            self.assertIn("self-hosted runner", MODULE.check_workflows(root)[0])

    def test_markdown_rejects_missing_links_and_private_paths(self) -> None:
        with tempfile.TemporaryDirectory() as value:
            root = Path(value)
            (root / "doc.md").write_text(
                "[missing](missing.md) splinterm-brain\n", encoding="utf-8"
            )
            errors = MODULE.check_markdown(root)
            self.assertTrue(any("missing local link" in error for error in errors))
            self.assertTrue(any("prohibited private path" in error for error in errors))

    def test_worktree_checks_new_markdown_without_reading_deleted_or_ignored_files(self) -> None:
        with tempfile.TemporaryDirectory() as value:
            root = Path(value)
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            (root / "old.md").touch()
            subprocess.run(["git", "add", "old.md"], cwd=root, check=True)
            (root / "old.md").unlink()
            (root / ".gitignore").write_text("ignored.md\n")
            for name in ["new page.md", "ignored.md"]:
                (root / name).write_text("[missing](missing.md)")
            self.assertEqual(MODULE.markdown_files(root), [root / "old.md"])
            self.assertEqual(
                MODULE.check_markdown(root, worktree=True),
                ["new page.md has missing local link: missing.md"],
            )

    def test_generated_srcinfo_is_compared_when_makepkg_exists(self) -> None:
        source = SCRIPT.read_text(encoding="utf-8")
        self.assertIn('shutil.which("makepkg")', source)
        self.assertIn('["makepkg", "--printsrcinfo"]', source)


if __name__ == "__main__":
    unittest.main()
