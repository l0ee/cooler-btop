%global debug_package %{nil}

Name:           cooler-btop
Version:        3.0.0
Release:        1%{?dist}
Summary:        Fast, low-overhead Linux system monitor with terminal and local web interfaces

License:        MIT
URL:            https://github.com/l0ee/cooler-btop
Source0:        cooler-btop-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  rust >= 1.89
BuildRequires:  gcc
BuildRequires:  desktop-file-utils
BuildRequires:  appstream

%description
Cooler btop is a native Rust Linux system monitor displaying CPU, memory,
storage, network, GPU, and process telemetry in a fast terminal interface.
An explicitly started local read-only web dashboard and JSON/SSE API is
also available.

%prep
%autosetup -n cooler-btop-%{version}

%build
cargo build --release --locked --offline --bin cooler-btop

%install
install -Dpm 0755 target/release/cooler-btop \
    %{buildroot}%{_bindir}/cooler-btop
install -Dpm 0644 packaging/io.github.l0ee.cooler_btop.desktop \
    %{buildroot}%{_datadir}/applications/io.github.l0ee.cooler_btop.desktop
install -Dpm 0644 packaging/io.github.l0ee.cooler_btop.svg \
    %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/io.github.l0ee.cooler_btop.svg
install -Dpm 0644 packaging/io.github.l0ee.cooler_btop.metainfo.xml \
    %{buildroot}%{_metainfodir}/io.github.l0ee.cooler_btop.metainfo.xml
install -Dpm 0644 packaging/cooler-btop.1 \
    %{buildroot}%{_mandir}/man1/cooler-btop.1

%check
cargo test --locked --offline
desktop-file-validate %{buildroot}%{_datadir}/applications/io.github.l0ee.cooler_btop.desktop
appstreamcli validate --no-net \
    %{buildroot}%{_metainfodir}/io.github.l0ee.cooler_btop.metainfo.xml

%files
%license LICENSE
%doc README.md CHANGELOG.md
%{_bindir}/cooler-btop
%{_datadir}/applications/io.github.l0ee.cooler_btop.desktop
%{_datadir}/icons/hicolor/scalable/apps/io.github.l0ee.cooler_btop.svg
%{_metainfodir}/io.github.l0ee.cooler_btop.metainfo.xml
%{_mandir}/man1/cooler-btop.1*

%changelog
* Thu Dec 31 2026 l0ee <l0ee@users.noreply.github.com> - 3.0.0-1
- Rewrote Cooler btop in pure Rust with Ratatui TUI, direct /proc and /sys telemetry, and native HTTP/SSE daemon

* Sun Sep 13 2026 l0ee <l0ee@users.noreply.github.com> - 2.0.0-1
- Initial Fedora 44 and Nobara desktop package
