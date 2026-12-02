SHELL := /bin/bash
HERE := $(shell cd "$(dir $(lastword $(MAKEFILE_LIST)))" && pwd)
ROOT := $(shell cd "$(HERE)/.." && pwd)

.PHONY: help dist notices bindist rpm deb arch alpine nix gentoo guix void slackware snap flatpak homebrew crates checksums validate clean

help:
	@echo "packaging targets:"
	@echo "  validate  - syntax-check every recipe and cargo package contents"
	@echo "  dist      - build the vendored source tarball in dist/"
	@echo "  notices   - write dist/THIRD-PARTY-NOTICES from Cargo.lock"
	@echo "  bindist   - wrap prebuilt static binaries (ARCHES=\"x86_64 aarch64\")"
	@echo "  rpm       - build portable x86_64 + aarch64 RPMs into rpm-out/"
	@echo "  deb       - dpkg-buildpackage -b (source package)"
	@echo "  arch      - makepkg (AUR source package)"
	@echo "  alpine    - abuild -r"
	@echo "  nix       - nix build"
	@echo "  gentoo    - ebuild manifest/merge in a local overlay"
	@echo "  slackware - SlackBuild -> .txz"
	@echo "  crates    - cargo publish --dry-run"
	@echo "  checksums - fill SHA placeholders in recipes from dist/ artifacts"
	@echo "  clean     - remove dist/"
	@echo ""
	@echo "Other recipes are templates for their native build services:"
	@echo "  packaging/{guix,void,snap,flatpak,homebrew}/"

validate:
	@bash "$(HERE)/scripts/validate.sh"

dist:
	@bash "$(HERE)/scripts/make-dist.sh"

notices:
	@mkdir -p "$(ROOT)/dist"
	@bash "$(HERE)/scripts/gen-notices.sh" > "$(ROOT)/dist/THIRD-PARTY-NOTICES"
	@echo "wrote $(ROOT)/dist/THIRD-PARTY-NOTICES"

bindist:
	@set -e; for a in $${ARCHES:-x86_64}; do \
	    case "$$a" in \
	        x86_64) t=x86_64-unknown-linux-musl ;; \
	        aarch64) t=aarch64-unknown-linux-musl ;; \
	        *) echo "unknown arch $$a" >&2; exit 2 ;; \
	    esac; \
	    b="$(ROOT)/target/$$t/release-nosym/systop"; \
	    test -x "$$b" || { echo "missing $$b (build it first)" >&2; exit 1; }; \
	    bash "$(HERE)/scripts/make-bin-dist.sh" "$$t" "$$b"; \
	done

rpm: dist
	@bash "$(HERE)/scripts/build-rpm.sh"

deb: dist
	@bash "$(HERE)/scripts/build-deb.sh"

arch: dist
	@bash "$(HERE)/scripts/build-arch.sh"

alpine: dist
	@bash "$(HERE)/scripts/build-alpine.sh"

nix:
	@nix build "$(HERE)/nix#systop"

gentoo: dist
	@bash "$(HERE)/scripts/build-gentoo.sh"

slackware: dist
	@bash "$(HERE)/scripts/build-slackware.sh"

crates:
	@bash "$(HERE)/cratesio/publish.sh" --dry-run

# Pass ARGS="--source" after uploading the final tarball to also fill the
# source-tarball checksums (see fill-checksums.sh for the required ordering).
checksums:
	@bash "$(HERE)/scripts/fill-checksums.sh" $(ARGS)

clean:
	rm -rf "$(ROOT)/dist" "$(ROOT)/.dist-work"
