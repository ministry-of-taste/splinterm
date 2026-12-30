from __future__ import annotations

from email.parser import Parser
from email.utils import parsedate_to_datetime
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
RPM_SPEC = ROOT / "packaging/rpm/splinterm.spec"
DEBIAN_DIR = ROOT / "packaging/debian"


def workspace_version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    section = text.split("[workspace.package]", 1)[1]
    match = re.search(r'^version\s*=\s*"([^"]+)"$', section, re.MULTILINE)
    assert match is not None
    return match.group(1)


class DistroPackagingTests(unittest.TestCase):
    def test_rpm_spec_declares_dual_arch_split_packages_and_honest_permissions(self) -> None:
        spec = RPM_SPEC.read_text(encoding="utf-8")
        raw_version = workspace_version()
        expected_version = raw_version.replace("-", "~")
        self.assertRegex(spec, rf"(?m)^Name:\s+splinterm$")
        self.assertRegex(spec, rf"(?m)^%global\s+upstream_version\s+{re.escape(raw_version)}$")
        self.assertRegex(spec, rf"(?m)^Version:\s+{re.escape(expected_version)}$")
        self.assertIn(
            "Source0:        %{url}/releases/download/v%{upstream_version}/%{name}-%{upstream_version}.tar.gz",
            spec,
        )
        self.assertIn("%autosetup -n %{name}-%{upstream_version}", spec)
        self.assertIn('--version "%{upstream_version}"', spec)
        self.assertRegex(spec, r"(?m)^ExclusiveArch:\s+x86_64 aarch64$")
        self.assertIn("%package mcp", spec)
        self.assertIn("Requires:       %{name}%{?_isa} = %{version}-%{release}", spec)
        self.assertIn("%global debug_package %{nil}", spec)
        self.assertIn("%define __strip /bin/true", spec)
        self.assertIn("%global _lto_cflags %{nil}", spec)
        self.assertIn("--architecture \"%{_arch}\"", spec)
        self.assertIn("package-provenance-v1.json", spec)
        self.assertIn("%{_userunitdir}/splinterd.service", spec)
        self.assertIn("%{_userunitdir}/app-splinterm.slice", spec)
        self.assertIn("com.oldjobobo.splinterm.desktop", spec)
        self.assertIn("com.oldjobobo.splinterm.remotes.desktop", spec)
        self.assertIn("com.oldjobobo.splinterm.svg", spec)
        self.assertIn("com.oldjobobo.splinterm.metainfo.xml", spec)
        self.assertIn("desktop-file-validate", spec)
        self.assertIn("appstreamcli validate --no-net", spec)

        # Honest packaging: never restart user daemons or mutate home/etc/Omarchy.
        for forbidden_section in ("\n%pre\n", "\n%post\n", "\n%preun\n", "\n%postun\n"):
            self.assertNotIn(forbidden_section, spec)
        for forbidden_path in ("/home/", "/etc/", "/usr/share/omarchy", "systemctl "):
            self.assertNotIn(forbidden_path, spec)

        # Main %files must not ship splinterm-mcp; %files mcp must ship it.
        main_files = spec.split("\n%files\n", 1)[1].split("\n%files mcp\n", 1)[0]
        mcp_files = spec.split("\n%files mcp\n", 1)[1].split("\n%changelog\n", 1)[0]
        self.assertNotIn("splinterm-mcp", main_files)
        self.assertNotIn("mcp.md", main_files)
        self.assertIn("%{_bindir}/splinterm-mcp", mcp_files)
        self.assertIn("%{_docdir}/splinterm/mcp.md", mcp_files)

        # Verify %changelog entry date and version.
        changelog = spec.split("\n%changelog\n", 1)[1].strip()
        self.assertRegex(
            changelog.splitlines()[0],
            rf"^\* [A-Z][a-z]{{2}} [A-Z][a-z]{{2}} [ 0-9]\d \d{{4}} .+ - {re.escape(expected_version)}-1$",
        )
        for match in re.finditer(r"install -Dm0[67][45]5 ([^ ]+)", spec):
            source = match.group(1)
            if source.startswith(("target/", '"docs/')):
                continue
            self.assertTrue((ROOT / source).is_file(), f"missing RPM source: {source}")
        for doc in re.findall(r"  ([a-z0-9_-]+\.md)", spec):
            self.assertTrue((ROOT / "docs" / doc).is_file(), f"missing RPM doc: {doc}")

    def test_debian_control_is_valid_rfc822_and_splits_mcp_for_amd64_and_arm64(self) -> None:
        text = (DEBIAN_DIR / "control").read_text(encoding="utf-8")
        stanzas = [
            Parser().parsestr(block)
            for block in text.strip().split("\n\n")
            if block.strip()
        ]
        self.assertEqual(len(stanzas), 3)
        source, main_pkg, mcp_pkg = stanzas
        self.assertEqual(source["Source"], "splinterm")
        self.assertEqual(source["Rules-Requires-Root"], "no")
        self.assertIn("debhelper-compat (= 13)", source["Build-Depends"])
        self.assertEqual(main_pkg["Package"], "splinterm")
        self.assertEqual(main_pkg["Architecture"], "amd64 arm64")
        self.assertIn("splinterm-mcp (= ${binary:Version})", main_pkg["Suggests"])
        self.assertEqual(mcp_pkg["Package"], "splinterm-mcp")
        self.assertEqual(mcp_pkg["Architecture"], "amd64 arm64")
        self.assertIn("splinterm (= ${binary:Version})", mcp_pkg["Depends"])

    def test_debian_rules_install_links_changelog_and_copyright_are_honest(self) -> None:
        rules_path = DEBIAN_DIR / "rules"
        self.assertTrue(
            bool(rules_path.stat().st_mode & stat.S_IXUSR),
            "packaging/debian/rules must be executable",
        )
        rules = rules_path.read_text(encoding="utf-8")
        self.assertTrue(rules.startswith("#!/usr/bin/make -f\n"))
        self.assertIn("ifeq ($(DEB_HOST_ARCH),amd64)", rules)
        self.assertIn("SPLINTERM_ARCH := x86_64", rules)
        self.assertIn("else ifeq ($(DEB_HOST_ARCH),arm64)", rules)
        self.assertIn("SPLINTERM_ARCH := aarch64", rules)
        self.assertIn(
            "SPLINTERM_UPSTREAM_VERSION := $(subst ~,-,$(DEB_VERSION_UPSTREAM))",
            rules,
        )
        self.assertIn('--version "$(SPLINTERM_UPSTREAM_VERSION)"', rules)
        self.assertIn('--architecture "$(SPLINTERM_ARCH)"', rules)
        if shutil.which("make") is not None:
            with tempfile.TemporaryDirectory() as directory:
                stubbed = Path(directory) / "rules"
                stubbed.write_text(
                    re.sub(
                        r"^include /usr/share/dpkg/.*$",
                        "# stubbed",
                        rules,
                        flags=re.MULTILINE,
                    ),
                    encoding="utf-8",
                )
                result = subprocess.run(
                    [
                        "make",
                        "-n",
                        "-f",
                        str(stubbed),
                        "DEB_HOST_ARCH=arm64",
                        "DEB_VERSION_UPSTREAM=0.4.0~rc.1",
                        "SPLINTERM_BUILD_COMMIT=" + "1" * 40,
                        "override_dh_auto_install",
                    ],
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertIn('--version "0.4.0-rc.1"', result.stdout)
                self.assertIn('--architecture "aarch64"', result.stdout)
        self.assertIn("override_dh_strip:", rules)
        self.assertIn("override_dh_dwz:", rules)
        self.assertIn(
            "dh_installsystemduser --no-enable --no-start --no-restart-after-upgrade --no-stop-on-upgrade",
            rules,
        )
        self.assertIn("desktop-file-validate", rules)
        self.assertIn("appstreamcli validate --no-net", rules)
        # Ensure Make recipe lines use tabs, not leading spaces.
        for line in rules.splitlines():
            if line.startswith("    "):
                self.fail(f"packaging/debian/rules has space-indented recipe line: {line!r}")

        main_install = {
            line.strip()
            for line in (DEBIAN_DIR / "splinterm.install").read_text(encoding="utf-8").splitlines()
            if line.strip()
        }
        mcp_install = {
            line.strip()
            for line in (DEBIAN_DIR / "splinterm-mcp.install").read_text(encoding="utf-8").splitlines()
            if line.strip()
        }
        self.assertFalse(main_install & mcp_install, "main and mcp install lists overlap")
        self.assertNotIn("usr/bin/splinterm-mcp", main_install)
        self.assertIn("usr/bin/splinterm-mcp", mcp_install)
        for required in (
            "usr/bin/splinterm",
            "usr/bin/splinterd",
            "usr/bin/splinterm-relay",
            "usr/bin/splinterm-pty-child",
            "usr/lib/systemd/user/splinterd.service",
            "usr/lib/systemd/user/app-splinterm.slice",
            "usr/share/applications/com.oldjobobo.splinterm.desktop",
            "usr/share/applications/com.oldjobobo.splinterm.remotes.desktop",
            "usr/share/icons/hicolor/scalable/apps/com.oldjobobo.splinterm.svg",
            "usr/share/metainfo/com.oldjobobo.splinterm.metainfo.xml",
            "usr/share/splinterm/package-provenance-v1.json",
        ):
            self.assertIn(required, main_install)
        for path in main_install | mcp_install:
            self.assertFalse(
                path.startswith(("etc/", "home/", "usr/share/omarchy/")),
                f"forbidden installed path: {path}",
            )

        links = (DEBIAN_DIR / "splinterm.links").read_text(encoding="utf-8").splitlines()
        for entry in links:
            target, link_name = entry.split()
            self.assertIn(target, main_install)
            self.assertTrue(link_name.startswith("usr/bin/"))

        # No Debian maintainer scripts mutating user state or restarting daemons.
        for forbidden_script in (
            "postinst", "preinst", "prerm", "postrm",
            "splinterm.postinst", "splinterm.prerm", "splinterm.postrm",
        ):
            self.assertFalse((DEBIAN_DIR / forbidden_script).exists())

        changelog = (DEBIAN_DIR / "changelog").read_text(encoding="utf-8")
        expected_version = workspace_version().replace("-", "~")
        self.assertTrue(changelog.startswith(f"splinterm ({expected_version}-1) "))
        dates = []
        for entry in re.split(r"\n(?=splinterm \()", changelog):
            trailers = [line for line in entry.splitlines() if line.startswith(" -- ")]
            self.assertEqual(len(trailers), 1, entry)
            self.assertEqual(entry.rstrip().splitlines()[-1], trailers[0])
            date = parsedate_to_datetime(trailers[0].split("  ", 1)[1])
            self.assertIsNotNone(date.tzinfo)
            dates.append(date)
        self.assertEqual(dates, sorted(dates, reverse=True))
        self.assertEqual(dates[-1].year, 2026)

        copyright_text = (DEBIAN_DIR / "copyright").read_text(encoding="utf-8")
        self.assertTrue(
            copyright_text.startswith(
                "Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/"
            )
        )
        self.assertIn("License: MIT", copyright_text)
        self.assertIn("License: Apache-2.0", copyright_text)
        self.assertEqual(
            (DEBIAN_DIR / "source/format").read_text(encoding="utf-8").strip(),
            "3.0 (quilt)",
        )

    def test_arch_source_recipes_and_nix_support_x86_64_and_aarch64(self) -> None:
        for relative in ("packaging/PKGBUILD", "packaging/aur/PKGBUILD"):
            text = (ROOT / relative).read_text(encoding="utf-8")
            self.assertIn("arch=('x86_64' 'aarch64')", text, relative)
            self.assertIn('--architecture "$CARCH"', text, relative)
        aur_srcinfo = (ROOT / "packaging/aur/.SRCINFO").read_text(encoding="utf-8")
        self.assertIn("\tarch = x86_64\n\tarch = aarch64\n", aur_srcinfo)

        flake = (ROOT / "flake.nix").read_text(encoding="utf-8")
        self.assertIn('"x86_64-linux"', flake)
        self.assertIn('"aarch64-linux"', flake)
        self.assertIn("splinterm-no-gpu", flake)

        nix_pkg = (ROOT / "nix/package.nix").read_text(encoding="utf-8")
        self.assertIn("stdenv.hostPlatform.uname.processor", nix_pkg)
        self.assertIn('"crates/splinterm-gpu"', nix_pkg)
        self.assertIn("vulkan-loader", nix_pkg)
        self.assertIn("libGL", nix_pkg)
        self.assertIn("withGpu ? true", nix_pkg)
        self.assertIn("buildNoDefaultFeatures = !withGpu;", nix_pkg)
        self.assertIn("patchelf --add-rpath", nix_pkg)
        self.assertNotIn("wrapProgram", nix_pkg)
        self.assertIn('"aarch64-linux"', nix_pkg)
        # RUNPATH patching must happen before provenance hashing.
        self.assertLess(
            nix_pkg.index("patchelf --add-rpath"),
            nix_pkg.index("generate-package-provenance.py"),
        )

    def test_ci_packaging_lint_job_is_mandatory_and_non_graphical(self) -> None:
        workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        job = workflow.split("\n  packaging-lint:\n", 1)[1].split("\n  nix:\n", 1)[0]
        self.assertIn("rpmspec --parse --target", job)
        self.assertIn("x86_64-redhat-linux", job)
        self.assertIn("aarch64-redhat-linux", job)
        self.assertIn("dpkg-parsechangelog -l packaging/debian/changelog", job)
        self.assertIn("desktop-file-validate", job)
        self.assertIn("appstreamcli validate --no-net", job)
        self.assertIn("test_distro_packaging.py", job)
        self.assertNotIn("continue-on-error", job)
        self.assertNotIn("omarchy-vm.sh", job)


if __name__ == "__main__":
    unittest.main()
