# Fedora RPM package specification for Splinterm.
#
# Honest packaging contract:
# - Never modifies user home directories, /etc, or Omarchy configurations.
# - Never enables, starts, stops, or restarts user systemd services in scriptlets
#   (a running splinterd owns live user shells).
# - Keeps splinterm-mcp as an opt-in subpackage pinned to the exact main release.
# - Preserves release-stripped ELF bytes so package-provenance-v1.json digests
#   match the installed /usr/bin/splinterd and /usr/bin/splinterm pair.

%{!?_userunitdir: %global _userunitdir %{_prefix}/lib/systemd/user}

# Cargo's release profile already strips symbols; post-install RPM stripping
# would invalidate the package-provenance-v1.json binary digests.
%global debug_package %{nil}
%global _enable_debug_package 0
%define __strip /bin/true
# Rust's linker needs native QuickJS objects for splinterm-mcp; disable GCC LTO.
%global _lto_cflags %{nil}
# Exact Cargo/SemVer version (keeps '-' for prereleases while Version uses '~').
%global upstream_version 0.4.0

Name:           splinterm
Version:        0.4.0
Release:        1%{?dist}
Summary:        Persistent Wayland terminal for humans and bounded automation

License:        MIT AND Apache-2.0
URL:            https://github.com/ministry-of-taste/splinterm
Source0:        %{url}/releases/download/v%{upstream_version}/%{name}-%{upstream_version}.tar.gz

ExclusiveArch:  x86_64 aarch64

BuildRequires:  appstream
BuildRequires:  cargo >= 1.88
BuildRequires:  desktop-file-utils
BuildRequires:  gcc
BuildRequires:  pkgconfig(fontconfig)
BuildRequires:  pkgconfig(freetype2)
BuildRequires:  pkgconfig(pixman-1)
BuildRequires:  pkgconfig(wayland-client)
BuildRequires:  pkgconfig(xkbcommon)
BuildRequires:  python3
BuildRequires:  rust >= 1.88
BuildRequires:  systemd-rpm-macros

Requires:       fontconfig
Requires:       hicolor-icon-theme
Requires:       python3
Requires:       util-linux

Recommends:     google-noto-color-emoji-fonts
Recommends:     google-noto-sans-cjk-fonts
Recommends:     mesa-libEGL
Recommends:     openssh-clients
Recommends:     systemd
Recommends:     vulkan-loader
Recommends:     xdg-utils

Suggests:       %{name}-mcp = %{version}-%{release}
Suggests:       xdg-terminal-exec

%description
Splinterm is a native Wayland terminal paired with a persistent headless
session daemon (splinterd) and SSH relay (splinterm-relay). It keeps shells,
pane layouts, and scrollback alive across window restarts and supports
explicitly policy-scoped automation.

Installing this package never modifies user home directories, never enables or
restarts user systemd units, and never alters desktop default-terminal settings.

%package mcp
Summary:        Policy-scoped MCP stdio adapter for Splinterm
Requires:       %{name}%{?_isa} = %{version}-%{release}

%description mcp
Optional Model Context Protocol (MCP) stdio adapter for Splinterm. It is
packaged separately so installations remain opt-in, and it fails closed until
explicitly authorized in the user's Splinterm policy file.

%prep
%autosetup -n %{name}-%{upstream_version}

%build
%{?splinterm_commit:export SPLINTERM_BUILD_COMMIT="%{splinterm_commit}"}
export SPLINTERM_BUILD_PROVENANCE="${SPLINTERM_BUILD_PROVENANCE:-%{?splinterm_provenance}%{!?splinterm_provenance:release-candidate}}"
: "${SPLINTERM_BUILD_COMMIT:?package build requires exact source commit (set SPLINTERM_BUILD_COMMIT or --define splinterm_commit <sha>)}"
export CARGO_TARGET_DIR=target
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-D warnings"
cargo build --frozen --release \
  -p splinterm -p splinterd -p splinterm-relay -p splinterm-pty -p splinterm-mcp

%install
%{?splinterm_commit:export SPLINTERM_BUILD_COMMIT="%{splinterm_commit}"}
export SPLINTERM_BUILD_PROVENANCE="${SPLINTERM_BUILD_PROVENANCE:-%{?splinterm_provenance}%{!?splinterm_provenance:release-candidate}}"
: "${SPLINTERM_BUILD_COMMIT:?package install requires exact source commit (set SPLINTERM_BUILD_COMMIT or --define splinterm_commit <sha>)}"

install -Dm0755 target/release/splinterm %{buildroot}%{_bindir}/splinterm
install -Dm0755 target/release/splinterd %{buildroot}%{_bindir}/splinterd
install -Dm0755 target/release/splinterm-relay %{buildroot}%{_bindir}/splinterm-relay
install -Dm0755 target/release/splinterm-pty-child %{buildroot}%{_bindir}/splinterm-pty-child
install -Dm0755 target/release/splinterm-mcp %{buildroot}%{_bindir}/splinterm-mcp

python3 tools/package/generate-package-provenance.py \
  --commit "$SPLINTERM_BUILD_COMMIT" \
  --provenance "$SPLINTERM_BUILD_PROVENANCE" \
  --version "%{upstream_version}" \
  --architecture "%{_arch}" \
  --daemon "%{buildroot}%{_bindir}/splinterd" \
  --client "%{buildroot}%{_bindir}/splinterm" \
  --output "%{buildroot}%{_datadir}/splinterm/package-provenance-v1.json"

install -Dm0755 dist/bin/splinterm-xdg-terminal-exec \
  %{buildroot}%{_bindir}/splinterm-xdg-terminal-exec
ln -s splinterm-xdg-terminal-exec %{buildroot}%{_bindir}/splinterm-dojos
ln -s splinterm-xdg-terminal-exec %{buildroot}%{_bindir}/splinterm-sessions
ln -s splinterm-xdg-terminal-exec %{buildroot}%{_bindir}/splinterm-reopen
install -Dm0755 tools/automation/splinterm-dojo-picker.py \
  %{buildroot}%{_bindir}/splinterm-dojo-picker
ln -s splinterm-dojo-picker %{buildroot}%{_bindir}/splinterm-session-picker

install -Dm0644 dist/applications/com.oldjobobo.splinterm.desktop \
  %{buildroot}%{_datadir}/applications/com.oldjobobo.splinterm.desktop
install -Dm0644 dist/applications/com.oldjobobo.splinterm.remotes.desktop \
  %{buildroot}%{_datadir}/applications/com.oldjobobo.splinterm.remotes.desktop
install -Dm0644 dist/metainfo/com.oldjobobo.splinterm.metainfo.xml \
  %{buildroot}%{_datadir}/metainfo/com.oldjobobo.splinterm.metainfo.xml
install -Dm0644 dist/icons/com.oldjobobo.splinterm.svg \
  %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/com.oldjobobo.splinterm.svg
install -Dm0644 dist/systemd/user/splinterd.service \
  %{buildroot}%{_userunitdir}/splinterd.service
install -Dm0644 dist/systemd/user/app-splinterm.slice \
  %{buildroot}%{_userunitdir}/app-splinterm.slice

install -Dm0644 README.md %{buildroot}%{_docdir}/splinterm/README.md
install -Dm0644 config/splinterm/config.ini %{buildroot}%{_docdir}/splinterm/config.ini
install -Dm0644 config/splinterm/presets.toml \
  %{buildroot}%{_docdir}/splinterm/presets.example.toml
install -Dm0644 config/splinterm/theme.json %{buildroot}%{_docdir}/splinterm/theme.json
install -Dm0644 dist/xdg-terminals.list %{buildroot}%{_docdir}/splinterm/xdg-terminals.list
for doc in \
  accessibility.md \
  automation.md \
  cli.md \
  configuration.md \
  headless.md \
  images.md \
  integrations.md \
  mcp.md \
  packaging.md \
  presets.md \
  remote.md \
  usage.md; do
  install -Dm0644 "docs/$doc" "%{buildroot}%{_docdir}/splinterm/$doc"
done

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/com.oldjobobo.splinterm.desktop
desktop-file-validate %{buildroot}%{_datadir}/applications/com.oldjobobo.splinterm.remotes.desktop
appstreamcli validate --no-net %{buildroot}%{_datadir}/metainfo/com.oldjobobo.splinterm.metainfo.xml

# Intentionally no %%post / %%preun / %%postun scriptlets: Splinterm never
# restarts running user daemons, enables services, or edits user configuration.

%files
%license LICENSE THIRD_PARTY.md
%attr(0755,root,root) %{_bindir}/splinterm
%attr(0755,root,root) %{_bindir}/splinterd
%attr(0755,root,root) %{_bindir}/splinterm-relay
%attr(0755,root,root) %{_bindir}/splinterm-pty-child
%attr(0755,root,root) %{_bindir}/splinterm-xdg-terminal-exec
%{_bindir}/splinterm-dojos
%{_bindir}/splinterm-sessions
%{_bindir}/splinterm-reopen
%attr(0755,root,root) %{_bindir}/splinterm-dojo-picker
%{_bindir}/splinterm-session-picker
%attr(0644,root,root) %{_userunitdir}/splinterd.service
%attr(0644,root,root) %{_userunitdir}/app-splinterm.slice
%attr(0644,root,root) %{_datadir}/applications/com.oldjobobo.splinterm.desktop
%attr(0644,root,root) %{_datadir}/applications/com.oldjobobo.splinterm.remotes.desktop
%attr(0644,root,root) %{_datadir}/icons/hicolor/scalable/apps/com.oldjobobo.splinterm.svg
%attr(0644,root,root) %{_datadir}/metainfo/com.oldjobobo.splinterm.metainfo.xml
%dir %{_datadir}/splinterm
%attr(0644,root,root) %{_datadir}/splinterm/package-provenance-v1.json
%dir %{_docdir}/splinterm
%doc %{_docdir}/splinterm/README.md
%doc %{_docdir}/splinterm/config.ini
%doc %{_docdir}/splinterm/presets.example.toml
%doc %{_docdir}/splinterm/theme.json
%doc %{_docdir}/splinterm/xdg-terminals.list
%doc %{_docdir}/splinterm/accessibility.md
%doc %{_docdir}/splinterm/automation.md
%doc %{_docdir}/splinterm/cli.md
%doc %{_docdir}/splinterm/configuration.md
%doc %{_docdir}/splinterm/headless.md
%doc %{_docdir}/splinterm/images.md
%doc %{_docdir}/splinterm/integrations.md
%doc %{_docdir}/splinterm/packaging.md
%doc %{_docdir}/splinterm/presets.md
%doc %{_docdir}/splinterm/remote.md
%doc %{_docdir}/splinterm/usage.md

%files mcp
%license LICENSE THIRD_PARTY.md
%attr(0755,root,root) %{_bindir}/splinterm-mcp
%doc %{_docdir}/splinterm/mcp.md

%changelog
* Tue Dec 29 2026 OldJobobo <maintainers@splinterm.invalid> - 0.4.0-1
- Prepare mixed remote tabs, pane editing and shell integration for 0.4.0.

* Mon Dec 28 2026 OldJobobo <maintainers@splinterm.invalid> - 0.3.0-1
- Add Fedora RPM specification for splinterm and optional splinterm-mcp on x86_64 and aarch64.
