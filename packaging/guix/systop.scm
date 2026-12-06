;;; GNU Guix package definition.
;;; The release tarball carries vendored crates, so the build is offline.
;;; Licensed GPL-3.0-or-later; see the LICENSE file.

(define-module (systop)
  #:use-module (guix packages)
  #:use-module (guix download)
  #:use-module (guix build-system gnu)
  #:use-module (guix build utils)
  #:use-module (gnu packages rust)
  #:use-module (gnu packages gcc)
  #:use-module ((guix licenses) #:prefix license:))

(define-public systop
  (package
    (name "systop")
    (version "1.0.1")
    (source (origin
              (method url-fetch)
              (uri (string-append
                    "https://FIXME-RELEASE-HOST/systop/systop-"
                    version ".tar.xz"))
              (sha256 (base32 "FIXME-GUIX-HASH"))))
    (build-system gnu-build-system)
    (native-inputs (list rust cargo gcc))
    (arguments
     (list #:tests? #f                  ; tests need writable /proc and root
           #:phases
           #~(modify-phases %standard-phases
               (delete 'configure)
               (replace 'build
                 (lambda* (#:key inputs #:allow-other-keys)
                   (setenv "CARGO_HOME" (string-append (getcwd) "/.cargo-home"))
                   (setenv "CARGO_NET_OFFLINE" "true")
                   (mkdir-p (getenv "CARGO_HOME"))
                   (invoke "cargo" "build" "--profile" "release-nosym"
                           "--offline" "--locked")))
               (replace 'install
                 (lambda* (#:key outputs #:allow-other-keys)
                   (let* ((out (assoc-ref outputs "out"))
                          (bin (string-append out "/bin"))
                          (etc (string-append out "/etc/systop"))
                          (man (string-append out "/share/man/man1")))
                     (mkdir-p bin) (mkdir-p etc) (mkdir-p man)
                     (install-file "target/release-nosym/systop" bin)
                     (chmod (string-append bin "/systop") #o755)
                     (install-file "packaging/common/daemon.toml" etc)
                     (install-file "packaging/common/systop.1" man)))))))
    (synopsis "Low-overhead continuous profiler in one static binary")
    (description
     "systop is a single-binary Linux system monitor for virtualization
hosts and guests, providing live terminal views, a recording daemon and
offline replay with PMU flamegraph analysis.")
    (home-page "https://github.com/OpenCloudOS/systop")
    (license license:gpl3+)
    (supported-systems '("x86_64-linux" "aarch64-linux"))))
