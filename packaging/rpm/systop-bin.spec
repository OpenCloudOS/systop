# Portable binary repack spec. The payload is a statically linked musl
# binary that runs on any RPM-based distribution, so the package deliberately
# carries no Release increments, no %{?dist} tag and no dependencies.
#
# Callers do not need to choose a Release: rpm's mandatory metadata field
# defaults to neutral 0. An optional pkg_release macro can override it.
# _build_name_fmt always excludes it from the filename, yielding
# systop-<version>.<arch>.rpm (no -1, no .tl3 / .tos4 / .el8 suffix).

%global debug_package %{nil}
%global _build_name_fmt %%{ARCH}/%%{NAME}-%%{VERSION}.%%{ARCH}.rpm
%{!?pkg_version:%{error:pkg_version is required: build via packaging/scripts/build-rpm.sh}}

Name:           systop
Version:        %{?pkg_version}
Release:        %{?pkg_release}%{!?pkg_release:0}
Summary:        Low-overhead continuous profiler in one static binary
License:        GPL-3.0-or-later
URL:            https://github.com/OpenCloudOS/systop
ExclusiveArch:  x86_64 aarch64
Source0:        %{name}-%{version}-%{_arch}-linux-musl.tar.xz

# The binary is statically linked: no libc, no systemd, no toolchain deps.
AutoReqProv:    no

%description
systop is a single-binary Linux system monitor for virtualization hosts and
guests. This package contains the upstream statically linked release binary
and runs on any RPM-based distribution regardless of its version.

No scriptlets are shipped so the package has zero external requirements.
On systemd hosts, unit discovery / tmpfiles creation is handled by the
distribution's own triggers and boot services. On older hosts (e.g. CentOS 7
with rpm < 4.13) run `systemctl daemon-reload` once after installation.

%prep
%autosetup -n %{name}-%{version}-%{_arch}-linux-musl

%build
# nothing to build

%install
install -Dpm 755 bin/systop %{buildroot}%{_bindir}/systop
install -Dpm 644 etc/systop/daemon.toml %{buildroot}%{_sysconfdir}/systop/daemon.toml
install -Dpm 644 lib/systemd/system/systop.service %{buildroot}/usr/lib/systemd/system/systop.service
install -Dpm 644 usr/lib/tmpfiles.d/systop.conf %{buildroot}/usr/lib/tmpfiles.d/systop.conf
install -Dpm 644 etc/logrotate.d/systop %{buildroot}%{_sysconfdir}/logrotate.d/systop
install -Dpm 644 share/man/man1/systop.1 %{buildroot}%{_mandir}/man1/systop.1
install -Dpm 644 share/completions/systop.bash %{buildroot}%{_datadir}/bash-completion/completions/systop
install -Dpm 644 share/completions/_systop %{buildroot}%{_datadir}/zsh/site-functions/_systop
install -Dpm 644 share/completions/systop.fish %{buildroot}%{_datadir}/fish/vendor_completions.d/systop.fish

%files
%doc README.md README.zh-CN.md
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
- Portable binary package: no dist tag, no Release increment, no dependencies.
