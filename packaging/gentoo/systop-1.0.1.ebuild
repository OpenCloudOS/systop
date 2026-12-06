# Copyright 2026 systop maintainers
# Distributed under the terms of the GNU General Public License v3 or later

EAPI=8

inherit cargo systemd tmpfiles

DESCRIPTION="Low-overhead continuous profiler in one static binary"
HOMEPAGE="https://github.com/OpenCloudOS/systop"
SRC_URI="https://FIXME-RELEASE-HOST/systop/systop-${PV}.tar.xz"

# Gentoo's "+" suffix is its native spelling of SPDX GPL-3.0-or-later.
LICENSE="GPL-3+"
SLOT="0"
KEYWORDS="~amd64 ~arm64"
IUSE=""

# MSRV 1.88 comes from the dependency tree (blazesym / aya / ratatui).
BDEPEND="
    >=virtual/rust-1.88
    >=dev-lang/rust-1.88
"
RDEPEND="app-admin/logrotate"

# The release tarball ships vendored crates; cargo.eclass picks them up via
# the .cargo/config.toml shipped in the tarball. No clang is needed because
# the BPF objects are committed.
src_unpack() {
    cargo_src_unpack
}

src_compile() {
    export CARGO_NET_OFFLINE=true
    cargo_src_compile --profile release-nosym --offline --locked
}

src_test() {
    cargo_src_test --offline --locked
}

src_install() {
    dobin target/release-nosym/systop

    insinto /etc/systop
    newins packaging/common/daemon.toml daemon.toml

    systemd_dounit packaging/common/systop.service
    newtmpfilesd packaging/common/systop.tmpfiles.conf systop.conf

    insinto /etc/logrotate.d
    newins packaging/common/systop.logrotate systop

    doman packaging/common/systop.1

    insinto /usr/share/bash-completion/completions
    newins packaging/common/systop.bash systop
    insinto /usr/share/zsh/site-functions
    newins packaging/common/systop.zsh _systop
    insinto /usr/share/fish/vendor_completions.d
    newins packaging/common/systop.fish systop.fish

    dodoc README.md config-perf.toml config-virt.toml
    dolicenses LICENSE
}

pkg_postinst() {
    tmpfiles_process systop.conf
    elog "PMU recording is disabled by default. Review /etc/systop/daemon.toml,"
    elog "then run: systop daemon dryrun --config /etc/systop/daemon.toml"
}
