.PHONY: all build release install clean test dead-code help bpf bpf-trigger bpf-latency bpf-taskstate

# Development targets use the host toolchain; release/install pass --target
# explicitly so the static musl artifact lands under target/<triple>/release.
# Override for cross builds, e.g. `make install TARGET_TRIPLE=aarch64-unknown-linux-musl`.
TARGET_TRIPLE ?= x86_64-unknown-linux-musl
RELEASE_BIN := target/$(TARGET_TRIPLE)/release/systop

# Default target
all: release

# Compile BPF C programs (requires clang; output committed to git)
bpf: bpf-trigger bpf-latency bpf-taskstate bpf-kvm-exit bpf-oncpu
	clang -O2 -g -target bpf -D__TARGET_ARCH_x86 -I bpf/ -c bpf/task_iter.bpf.c -o bpf/task_iter.bpf.o
	@echo "BPF program compiled: bpf/task_iter.bpf.o"
	@ls -la bpf/task_iter.bpf.o

# Compile trigger BPF programs
#
# The emitted BPF bytecode is architecture-neutral, so one set of .o files runs
# on both x86_64 and aarch64 kernels; BPF_ARCH only selects the target macros.
# Override it (BPF_ARCH=arm64) when a program grows arch-specific includes.
BPF_ARCH ?= x86
bpf-trigger:
	clang -O2 -g -target bpf -D__TARGET_ARCH_$(BPF_ARCH) -I bpf/ -c bpf/sched_delay.bpf.c -o bpf/sched_delay.bpf.o
	clang -O2 -g -target bpf -D__TARGET_ARCH_$(BPF_ARCH) -I bpf/ -c bpf/trigger_long_vmexit.bpf.c -o bpf/trigger_long_vmexit.bpf.o
	clang -O2 -g -target bpf -D__TARGET_ARCH_$(BPF_ARCH) -I bpf/ -c bpf/trigger_long_dstate.bpf.c -o bpf/trigger_long_dstate.bpf.o
	clang -O2 -g -target bpf -D__TARGET_ARCH_$(BPF_ARCH) -I bpf/ -c bpf/trigger_long_syscall.bpf.c -o bpf/trigger_long_syscall.bpf.o
	@echo "BPF trigger programs compiled:"
	@ls -la bpf/sched_delay.bpf.o bpf/trigger_long_vmexit.bpf.o bpf/trigger_long_dstate.bpf.o bpf/trigger_long_syscall.bpf.o

# Compile latency histogram BPF programs.
# -mcpu=v1 forces the legacy BPF_XADD encoding for __sync_fetch_and_add; newer
# clang defaults to BPF_ATOMIC which older kernels' verifiers reject.
bpf-latency:
	clang -O2 -g -mcpu=v1 -target bpf -D__TARGET_ARCH_x86 -I bpf/ -c bpf/bio_latency.bpf.c -o bpf/bio_latency.bpf.o
	clang -O2 -g -mcpu=v1 -target bpf -D__TARGET_ARCH_x86 -I bpf/ -c bpf/runq_latency.bpf.c -o bpf/runq_latency.bpf.o
	@echo "BPF latency programs compiled:"
	@ls -la bpf/bio_latency.bpf.o bpf/runq_latency.bpf.o

bpf-taskstate:
	clang -O2 -mcpu=v1 -target bpf -c bpf/taskstate.bpf.c -o bpf/taskstate.bpf.o
	@echo "BPF taskstate program compiled: bpf/taskstate.bpf.o"

# Per-CPU task runtime for the CPU drill-down. Architecture-neutral bytecode.
bpf-oncpu:
	clang -O2 -g -mcpu=v1 -target bpf -I bpf/ -c bpf/oncpu_runtime.bpf.c -o bpf/oncpu_runtime.bpf.o
	@echo "BPF oncpu runtime program compiled: bpf/oncpu_runtime.bpf.o"

# KVM exit reason counting. Unlike the programs above this one *is*
# architecture specific: the kvm_exit tracepoint carries `ret`/`esr_ec` on
# arm64 and `exit_reason` on x86, so it is compiled once per arch and the
# runtime picks the object matching the host (see src/top/vmm/kvm_exit.rs).
# -mcpu=v1 forces the legacy BPF_XADD encoding for __sync_fetch_and_add.
bpf-kvm-exit:
	clang -O2 -g -mcpu=v1 -target bpf -D__TARGET_ARCH_arm64 -I bpf/ -c bpf/kvm_exit_stat.bpf.c -o bpf/kvm_exit_stat_aarch64.bpf.o
	clang -O2 -g -mcpu=v1 -target bpf -D__TARGET_ARCH_x86 -I bpf/ -c bpf/kvm_exit_stat.bpf.c -o bpf/kvm_exit_stat_x86_64.bpf.o
	@echo "BPF kvm_exit_stat programs compiled (per-arch):"
	@ls -la bpf/kvm_exit_stat_aarch64.bpf.o bpf/kvm_exit_stat_x86_64.bpf.o

# Development build
build:
	cargo build

# Release build (static musl artifact; dev targets use the host toolchain)
release:
	cargo build --release --target $(TARGET_TRIPLE)

# Install to system (requires root)
install: release
	install -m 755 $(RELEASE_BIN) /usr/local/bin/systop
	@echo "Installed $(RELEASE_BIN) to /usr/local/bin/systop"

# Uninstall from system (requires root)
uninstall:
	rm -f /usr/local/bin/systop
	@echo "Uninstalled from /usr/local/bin/systop"

# Clean build artifacts
clean:
	cargo clean

# Run tests
test:
	cargo test

# Check code without building
check:
	cargo check

# Report dead code hidden by module-level allow(dead_code)
dead-code:
	@cargo rustc --bin systop --locked --offline -- --force-warn dead_code 2>&1 \
	    | grep -E -A1 '^warning: .*never (used|constructed|read)' || true

# Format code
fmt:
	cargo fmt

# Run clippy linter
clippy:
	cargo clippy

# Show help
help:
	@echo "systop Makefile targets:"
	@echo "  make build          - Development build"
	@echo "  make release        - Optimized release build"
	@echo "  make install        - Install to /usr/local/bin (requires sudo)"
	@echo "  make uninstall      - Remove from /usr/local/bin (requires sudo)"
	@echo "  make clean          - Remove build artifacts"
	@echo "  make test           - Run tests"
	@echo "  make check          - Check code without building"
	@echo "  make dead-code      - Report dead code hidden by allow(dead_code)"
	@echo "  make fmt            - Format code"
	@echo "  make clippy         - Run linter"
	@echo "  make help           - Show this help"
