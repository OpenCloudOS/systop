{ lib
, rustPlatform
, stdenv
, installShellFiles
, src ? ../../.
}:

rustPlatform.buildRustPackage rec {
  pname = "systop";
  version = "1.0.0";

  inherit src;

  # Cargo.lock is tracked in the repository (see .gitignore). The source
  # tarball also ships vendored crates, but buildRustPackage resolves the
  # lockfile itself for crates.io dependencies.
  cargoLock = {
    lockFile = src + "/Cargo.lock";
    outputHashes = { };
  };

  nativeBuildInputs = [ installShellFiles ];

  # Nix's fixupPhase strips the release binary automatically. Do not pass
  # --profile release-nosym here: buildRustPackage already supplies --release
  # and cargo rejects both flags together.
  preBuild = ''
    export CARGO_NET_OFFLINE=true
  '';

  # The BPF objects are committed to the tree, so clang/llvm are not needed.
  postInstall = ''
    install -Dm644 ${src}/packaging/common/daemon.toml $out/etc/systop/daemon.toml
    install -Dm644 ${src}/packaging/common/systop.service $out/lib/systemd/system/systop.service
    install -Dm644 ${src}/packaging/common/systop.tmpfiles.conf $out/lib/tmpfiles.d/systop.conf
    install -Dm644 ${src}/packaging/common/systop.logrotate $out/etc/logrotate.d/systop
    installManPage ${src}/packaging/common/systop.1
    installShellCompletion \
      --bash ${src}/packaging/common/systop.bash \
      --zsh ${src}/packaging/common/systop.zsh \
      --fish ${src}/packaging/common/systop.fish
  '';

  # Some tests need a writable /proc or root-owned perf_event fds.
  doCheck = false;

  meta = with lib; {
    description = "Low-overhead continuous profiler in one static binary";
    homepage = "https://github.com/OpenCloudOS/systop";
    license = licenses.gpl3Plus;
    platforms = [ "x86_64-linux" "aarch64-linux" ];
    mainProgram = "systop";
  };
}
