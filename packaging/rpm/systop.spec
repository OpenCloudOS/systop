# Source-build spec for RPM-based distributions.
# Covers RHEL / CentOS / Rocky / Alma / Fedora / EPEL, TencentOS,
# OpenCloudOS, openEuler, Anolis and openSUSE.
# Requires rust >= 1.88 (see Cargo.toml MSRV). For older toolchains use
# systop-bin.spec, which repacks a prebuilt static binary instead.
# NOTE: paths are literal instead of %%{_unitdir}/%%{_tmpfilesdir} so the
# spec does not depend on systemd-rpm-macros being installed.
# This variant builds a dynamically linked binary for a distro repository;
# for a portable, dependency-free package use systop-bin.spec instead.
# No %{?dist} tag is required. rpm's mandatory Release metadata defaults to
# neutral 0 and can optionally be overridden with pkg_release;
# _build_name_fmt keeps it out of the filename.

%bcond_without check

%global debug_package %{nil}
%global _build_name_fmt %%{ARCH}/%%{NAME}-%%{VERSION}.%%{ARCH}.rpm
%{!?pkg_version:%{error:pkg_version is required: build via packaging/scripts/build-rpm.sh}}

Name:           systop
Version:        %{?pkg_version}
Release:        %{?pkg_release}%{!?pkg_release:0}
Summary:        Low-overhead continuous profiler in one static binary
License:        GPL-3.0-or-later
URL:            https://github.com/OpenCloudOS/systop
Source0:        %{name}-%{version}.tar.xz
ExclusiveArch:  x86_64 aarch64

# gcc >= 4.9 is required for C11 <stdatomic.h> used by mimalloc v3;
# clang is NOT required because the BPF objects are committed to the tree.
BuildRequires:  rust >= 1.88
BuildRequires:  cargo >= 1.88
BuildRequires:  gcc >= 4.9
BuildRequires:  systemd

%description
systop is a single-binary Linux system monitor for virtualization hosts and
guests. It provides a live terminal overview, a background recording daemon,
and offline replay plus PMU flamegraph analysis.

%prep
%autosetup -n %{name}-%{version}

%build
export CARGO_HOME="$PWD/.cargo-home"
export CARGO_NET_OFFLINE=true
mkdir -p "$CARGO_HOME"
cargo build --profile release-nosym --offline --locked

%install
install -Dpm 755 target/release-nosym/systop %{buildroot}%{_bindir}/systop
install -Dpm 644 packaging/common/daemon.toml %{buildroot}%{_sysconfdir}/systop/daemon.toml
install -Dpm 644 packaging/common/systop.service %{buildroot}/usr/lib/systemd/system/systop.service
install -Dpm 644 packaging/common/systop.tmpfiles.conf %{buildroot}/usr/lib/tmpfiles.d/systop.conf
install -Dpm 644 packaging/common/systop.logrotate %{buildroot}%{_sysconfdir}/logrotate.d/systop
install -Dpm 644 packaging/common/systop.1 %{buildroot}%{_mandir}/man1/systop.1
install -Dpm 644 packaging/common/systop.bash %{buildroot}%{_datadir}/bash-completion/completions/systop
install -Dpm 644 packaging/common/systop.zsh %{buildroot}%{_datadir}/zsh/site-functions/_systop
install -Dpm 644 packaging/common/systop.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/systop.fish

%if %{with check}
%check
export CARGO_HOME="$PWD/.cargo-home"
export CARGO_NET_OFFLINE=true
cargo test --offline --locked
%endif

%post
if [ -x /usr/bin/systemctl ]; then /usr/bin/systemctl daemon-reload >/dev/null 2>&1 || :; fi
if [ -x /usr/bin/systemd-tmpfiles ]; then /usr/bin/systemd-tmpfiles --create systop.conf >/dev/null 2>&1 || :; fi

%preun
if [ "$1" -eq 0 ] && [ -x /usr/bin/systemctl ]; then
    /usr/bin/systemctl --no-reload disable --now systop.service >/dev/null 2>&1 || :
fi

%postun
if [ -x /usr/bin/systemctl ]; then /usr/bin/systemctl daemon-reload >/dev/null 2>&1 || :; fi

%files
%doc README.md README.zh-CN.md
%doc config-perf.toml config-virt.toml
%{_bindir}/systop
%config(noreplace) %{_sysconfdir}/systop/daemon.toml
%config(noreplace) %{_sysconfdir}/logrotate.d/systop
/usr/lib/systemd/system/systop.service
/usr/lib/tmpfiles.d/systop.conf
%{_mandir}/man1/systop.1*
%{_datadir}/bash-completion/completions/systop
%{_datadir}/zsh/site-functions/_systop
%{_datadir}/fish/vendor_completions.d/systop.fish
%license LICENSE THIRD-PARTY-NOTICES

%changelog
* Mon Dec 28 2026 blingxue <blingxue@tencent.com> - 1.0.2
- Bump version to 1.0.2.

* Sun Dec 06 2026 blingxue <blingxue@tencent.com> - 1.0.1
- Bump version to 1.0.1.

* Mon Nov 23 2026 blingxue <blingxue@tencent.com> - 1.0.0
- Initial packaging.
