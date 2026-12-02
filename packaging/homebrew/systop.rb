# Linuxbrew formula. macOS and Windows are explicitly out of scope: systop
# depends on perf_event_open, /proc, MSR and eBPF.
class Systop < Formula
  desc "Low-overhead continuous profiler in one static binary"
  homepage "https://github.com/OpenCloudOS/systop"
  version "1.0.0"
  url "https://FIXME-RELEASE-HOST/systop/systop-1.0.0-x86_64-linux-musl.tar.xz"
  sha256 "1c36619106d311b666b287dfe670c8935bd3ed2a192b257f13f3975fb39f3b5d"
  license "GPL-3.0-or-later"
  head "https://github.com/OpenCloudOS/systop.git", branch: "master"

  depends_on :linux

  on_intel do
    url "https://FIXME-RELEASE-HOST/systop/systop-1.0.0-x86_64-linux-musl.tar.xz"
    sha256 "1c36619106d311b666b287dfe670c8935bd3ed2a192b257f13f3975fb39f3b5d"
  end

  on_arm do
    url "https://FIXME-RELEASE-HOST/systop/systop-1.0.0-aarch64-linux-musl.tar.xz"
    sha256 "6d48c9e8f6dfe91f9a8f29744194c2b652da5a93a658b62e38739c18a5dc512f"
  end

  def install
    bin.install "bin/systop"
    (etc/"systop").install "etc/systop/daemon.toml"
    man1.install "share/man/man1/systop.1"
    bash_completion.install "share/completions/systop.bash" => "systop"
    zsh_completion.install "share/completions/_systop"
    fish_completion.install "share/completions/systop.fish"
    doc.install "README.md"
    # The systemd unit is not useful under Linuxbrew's user prefix; ship it
    # as a documented example instead.
    (share/"doc").install "lib/systemd/system/systop.service"
  end

  def caveats
    <<~EOS
      The daemon requires root and a systemd unit at /etc/systemd/system/.
      An example unit is installed at #{share}/doc/systop.service.
      PMU recording is disabled by default in #{etc}/systop/daemon.toml.
      Linuxbrew installs into a user-writable prefix; PMU/MSR/eBPF features
      need a system package (rpm/deb/arch) or a root-owned binary instead.
    EOS
  end

  test do
    assert_match "Usage", shell_output("#{bin}/systop --help")
    assert_match "Usage", shell_output("#{bin}/systop pmu convert --help")
  end
end
