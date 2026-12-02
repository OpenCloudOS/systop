use crate::cli::Cli;
#[cfg(any(feature = "top", feature = "pmu", feature = "daemon"))]
use crate::cli::Commands;
#[cfg(feature = "daemon")]
use crate::cli::DaemonAction;
#[cfg(feature = "pmu")]
use crate::cli::PmuAction;
#[cfg(feature = "daemon")]
use anyhow::bail;
use clap::Parser;
#[cfg(any(feature = "pmu", feature = "daemon", feature = "module"))]
use std::path::PathBuf;
use std::process::exit;

// Override the default glibc allocator with mimalloc.
//
// Rationale: The PMU Reader hot path allocates a fresh `Vec<u64>` for
// every Bloom-miss `DictWriteRequest` (see daemon/pmu/core/reader.rs),
// and that Vec is dropped on a *different* thread (Dict Writer). With
// glibc ptmalloc2 this pattern hits the per-arena mutex on both the
// allocating and freeing side, which manifests on the Reader's flame
// graph as `__unlock → futex_wake → native_queued_spin_lock_slowpath`.
// mimalloc uses per-thread free-lists with lock-free cross-thread
// returns, eliminating the arena-mutex contention entirely.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// Shrink mimalloc's per-arena OS reservation from the 1 GiB default to
// a tighter bound. The `mimalloc` crate is pulled in with
// `default-features = false`, so the `extended` FFI bindings (incl.
// `mi_option_set`) are not exposed — declare the subset we need here.
//
// NOTE: `mi_option_arena_reserve` is a C enum *discriminant*, not a
// stable ABI constant. Its integer value depends on the mimalloc major
// version baked into `libmimalloc-sys`. We pin it against the v3
// layout (23) and sanity-check at boot via `mi_option_get`. If the
// sysmalloc upgrade ever reorders the enum this runtime check catches
// it before we silently write into the wrong option.
#[allow(non_camel_case_types)]
type mi_option_t = core::ffi::c_int;

// v3 `mi_option_e` ordinals for the options we tune.
// See libmimalloc-sys c_src/mimalloc/v3/include/mimalloc.h. The enum
// prefix (indices 0..=24) is stable across mimalloc v2.1+/v3, so these
// ordinals are safe for either linked version.
const MI_OPTION_ARENA_RESERVE: mi_option_t = 23;
// Whether mimalloc eagerly commits a whole arena on reservation.
// mimalloc's default is 2 ("commit eagerly on overcommit systems"),
// which on Linux means every reserved arena — including the per-NUMA
// arenas we hand it below — is committed *and faulted in full*, so a
// `num_nodes × arena_size` block stays resident (visible as fully
// populated AnonHugePages) even though the live working set is tiny.
// Setting it to 0 makes arenas commit lazily: only touched pages become
// resident, so RSS tracks the working set. The `mbind(MPOL_BIND)` we
// apply still pins those lazily-faulted pages to the right NUMA node.
const MI_OPTION_ARENA_EAGER_COMMIT: mi_option_t = 4;
// When 1, purging a freed region uses `MADV_DONTNEED` (RSS drops
// immediately) rather than `MADV_FREE`. This is already mimalloc's
// default; we set it explicitly to guard against a future default flip.
const MI_OPTION_PURGE_DECOMMITS: mi_option_t = 5;
// Milliseconds a freed region may linger before it is purged (default
// 10; a negative value disables purging entirely). Set explicitly for
// the same guard-rail reason.
const MI_OPTION_PURGE_DELAY: mi_option_t = 15;
// When 1, mimalloc must NOT request memory from the OS — it may only
// serve allocations from arenas that were programmatically reserved
// (via `mi_manage_os_memory_ex`). Combined with a bounded per-NUMA
// reservation this is a hard ceiling on total heap memory.
#[cfg(feature = "pmu")]
const MI_OPTION_DISALLOW_OS_ALLOC: mi_option_t = 17;

// 64 MiB, expressed in KiB as mimalloc's `_size` options require.
// Default is 1 GiB; we observed 92% of daemon RSS came from a single
// 1 GiB arena while the working-set was <40 MiB. 64 MiB keeps room
// for bursty Reader Vec<u64> allocations without forcing a fresh
// mmap for every small growth.
const MI_ARENA_RESERVE_KIB: core::ffi::c_long = 64 * 1024;

// Purge freed regions after 10 ms (mimalloc's default cadence) using
// `MADV_DONTNEED`.
const MI_PURGE_DELAY_MS: core::ffi::c_long = 10;

// Per-NUMA arena is sized from the node's online CPU count instead of a
// fixed 128 MiB (which assumed ~52 readers/node). The original tuning
// held the steady-state working set of ~52 reader threads in 128 MiB
// (~2.5 MiB/thread); with one Reader per CPU we budget ~2 MiB per CPU
// and clamp so tiny nodes still get a usable arena and large sockets
// (e.g. 192-CPU nodes) scale up instead of spilling into many 64 MiB
// fallback arenas. The reservation is lazy-faulted (`is_committed=false`)
// so a larger arena costs VmSize, not RSS.
#[cfg(feature = "pmu")]
const MI_ARENA_BYTES_PER_CPU: usize = 2 * 1024 * 1024;
#[cfg(feature = "pmu")]
const MI_PER_NUMA_ARENA_MIN_BYTES: usize = 64 * 1024 * 1024;
#[cfg(feature = "pmu")]
const MI_PER_NUMA_ARENA_MAX_BYTES: usize = 512 * 1024 * 1024;

/// Per-NUMA arena reservation in bytes, derived from the node's online
/// CPU count and clamped to `[MIN, MAX]`.
#[cfg(feature = "pmu")]
fn per_numa_arena_bytes(cpus_on_node: usize) -> usize {
    (cpus_on_node.max(1) * MI_ARENA_BYTES_PER_CPU)
        .clamp(MI_PER_NUMA_ARENA_MIN_BYTES, MI_PER_NUMA_ARENA_MAX_BYTES)
}

unsafe extern "C" {
    fn mi_option_set(option: mi_option_t, value: core::ffi::c_long);
    fn mi_option_get(option: mi_option_t) -> core::ffi::c_long;
    #[cfg(feature = "pmu")]
    fn mi_manage_os_memory_ex(
        start: *mut core::ffi::c_void,
        size: usize,
        is_committed: bool,
        is_pinned: bool,
        is_zero: bool,
        numa_node: core::ffi::c_int,
        exclusive: bool,
        arena_id: *mut core::ffi::c_void,
    ) -> bool;
}

/// Raise the soft RLIMIT_NOFILE to the hard limit. On big machines the MSR/PMC
/// collector (and PMU reader) open several perf fds per CPU — e.g. 208 CPUs *
/// ~10 fds = ~2k, well above the default 1024 soft limit — which would
/// otherwise make perf_event_open fail (EMFILE) on most CPUs and leave the
/// msr view blank. Best-effort; silently ignored if it fails.
fn raise_nofile_limit() {
    use libc::{RLIMIT_NOFILE, getrlimit, rlimit, setrlimit};
    unsafe {
        let mut rl: rlimit = std::mem::zeroed();
        if getrlimit(RLIMIT_NOFILE, &mut rl) == 0 && rl.rlim_cur < rl.rlim_max {
            rl.rlim_cur = rl.rlim_max;
            let _ = setrlimit(RLIMIT_NOFILE, &rl);
        }
    }
}

fn tune_mimalloc_arena_reserve() {
    // Safety: both symbols come from the same static libmimalloc we
    // already link via the #[global_allocator] above. Called exactly
    // once, before any worker thread spawns.
    unsafe {
        let before = mi_option_get(MI_OPTION_ARENA_RESERVE);
        mi_option_set(MI_OPTION_ARENA_RESERVE, MI_ARENA_RESERVE_KIB);
        let after = mi_option_get(MI_OPTION_ARENA_RESERVE);
        // If the enum shifted, `before` would most likely not be the
        // documented 1 GiB (= 1048576 KiB) default. We don't abort —
        // the allocator still works — but log loudly so a bad
        // libmimalloc upgrade is not silent.
        if after != MI_ARENA_RESERVE_KIB {
            eprintln!(
                "systop: mi_option_set(arena_reserve, {} KiB) ignored \
                 (get returned {} KiB, was {} KiB before). \
                 Check MI_OPTION_ARENA_RESERVE against the linked \
                 libmimalloc version.",
                MI_ARENA_RESERVE_KIB, after, before
            );
        }
    }
}

// Keep mimalloc's resident footprint bounded to the live working set.
//
// The dominant lever is `arena_eager_commit = 0`: mimalloc's default
// (2) eagerly commits whole arenas on an overcommit host, so the
// per-NUMA arenas we reserve below get faulted in full and never
// shrink — the root cause of the daemon's tens-of-GiB RSS on many-node
// machines. Disabling eager commit makes arenas fault lazily so RSS
// tracks actual use. `purge_decommits`/`purge_delay` are set to their
// documented defaults purely as a guard against a future default flip
// (MADV_DONTNEED on purge, 10 ms delay).
//
// Called once, before any worker thread spawns.
fn tune_mimalloc_purge() {
    unsafe {
        mi_option_set(MI_OPTION_ARENA_EAGER_COMMIT, 0);
        mi_option_set(MI_OPTION_PURGE_DECOMMITS, 1);
        mi_option_set(MI_OPTION_PURGE_DELAY, MI_PURGE_DELAY_MS);
        let eager = mi_option_get(MI_OPTION_ARENA_EAGER_COMMIT);
        let decommits = mi_option_get(MI_OPTION_PURGE_DECOMMITS);
        let delay = mi_option_get(MI_OPTION_PURGE_DELAY);
        if eager != 0 || decommits != 1 || delay != MI_PURGE_DELAY_MS {
            eprintln!(
                "systop: mi_option_set(arena_eager_commit=0, purge_decommits=1, \
                 purge_delay={} ms) not fully applied (get returned eager={}, \
                 decommits={}, delay={}). Check MI_OPTION_* ordinals against the \
                 linked libmimalloc version.",
                MI_PURGE_DELAY_MS, eager, decommits, delay
            );
        }
    }
}

// Pre-reserve one mimalloc arena per NUMA node, with each arena's
// physical pages bound to that node via `mbind(MPOL_BIND)`.
//
// mimalloc's per-thread heap searches arenas in two passes: first only
// NUMA-matching arenas, then any arena. By giving every node its own
// arena up front, the matching pass succeeds and Reader threads pinned
// to node N allocate from memory physically resident on node N. This
// eliminates the cross-NUMA Vec<u64> hand-off latency that a single
// shared arena would introduce.
//
// We use the lower-level `mi_manage_os_memory_ex` (rather than
// `mi_reserve_os_memory`) because the latter does not accept a NUMA
// node argument — we must do the mmap+mbind ourselves and hand the
// region to mimalloc. `is_committed=false` lets pages stay unfaulted
// at startup; mbind's MPOL_BIND policy applies to future faults too,
// so we get NUMA-local pages without paying RSS up front.
//
// `hard_cap_bytes`:
//   * `None`  — arenas are sized adaptively from each node's CPU count
//     ([`per_numa_arena_bytes`]) and mimalloc may still request more OS
//     memory on demand (no ceiling).
//   * `Some(total)` — `total` bytes are split equally across the nodes,
//     and `disallow_os_alloc` is enabled so mimalloc can NEVER exceed
//     the reserved budget. The cap is only armed if every node's
//     reservation succeeded; a partial reservation leaves it off so the
//     daemon degrades to soft behaviour instead of aborting at the first
//     over-budget allocation.
#[cfg(feature = "pmu")]
fn tune_mimalloc_reserve_per_numa_arenas(hard_cap_bytes: Option<usize>) {
    use crate::daemon::pmu::thread::NumaTopology;

    let topo = match NumaTopology::detect() {
        Ok(t) => t,
        Err(e) => {
            eprintln!(
                "systop: NUMA topology detect failed: {} (skipping per-NUMA arena reserve)",
                e
            );
            return;
        }
    };

    let page = match crate::daemon::mapping::page_size() {
        Ok(page) => page,
        Err(error) => {
            eprintln!(
                "systop: cannot determine page size: {error} (skipping per-NUMA arena reserve)"
            );
            return;
        }
    };
    let node_count = topo.nodes.len().max(1);
    let mut reserved: usize = 0;
    let mut failures: usize = 0;

    for node in &topo.nodes {
        let size = match hard_cap_bytes {
            Some(total) => ((total / node_count) & !(page - 1)).max(page),
            None => per_numa_arena_bytes(node.cpus.len()),
        };
        let nodemask: u64 = 1u64 << node.node_id;
        let maxnode = std::mem::size_of::<u64>() * 8 + 1;

        unsafe {
            let addr = libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if addr == libc::MAP_FAILED {
                eprintln!(
                    "systop: mmap({} MiB) for node {} arena failed: {}",
                    size / (1024 * 1024),
                    node.node_id,
                    std::io::Error::last_os_error()
                );
                failures += 1;
                continue;
            }

            let ret = libc::syscall(
                libc::SYS_mbind,
                addr,
                size,
                2i32, // MPOL_BIND
                &nodemask as *const u64,
                maxnode,
                0u32,
            );
            if ret != 0 {
                eprintln!(
                    "systop: mbind(node {}) failed: {} (unmapping)",
                    node.node_id,
                    std::io::Error::last_os_error()
                );
                libc::munmap(addr, size);
                failures += 1;
                continue;
            }

            let ok = mi_manage_os_memory_ex(
                addr,
                size,
                false, // is_committed: lazy-fault under MPOL_BIND
                false, // is_pinned
                false, // is_zero
                node.node_id as core::ffi::c_int,
                false, // exclusive
                std::ptr::null_mut(),
            );
            if !ok {
                eprintln!(
                    "systop: mi_manage_os_memory_ex(node {}) failed (unmapping)",
                    node.node_id
                );
                libc::munmap(addr, size);
                failures += 1;
                continue;
            }
            reserved += size;
        }
    }

    if let Some(total) = hard_cap_bytes {
        if failures == 0 {
            unsafe {
                mi_option_set(MI_OPTION_DISALLOW_OS_ALLOC, 1);
            }
            let armed = unsafe { mi_option_get(MI_OPTION_DISALLOW_OS_ALLOC) } == 1;
            eprintln!(
                "systop: mimalloc hard cap {}: reserved {} MiB across {} NUMA node(s) \
                 ({} MiB per node, requested {} MiB). Allocations beyond the reserved \
                 budget will fail and abort the daemon (panic=abort).",
                if armed {
                    "ARMED (disallow_os_alloc=1)"
                } else {
                    "NOT armed (option ignored)"
                },
                reserved / (1024 * 1024),
                topo.nodes.len(),
                reserved / node_count / (1024 * 1024),
                total / (1024 * 1024),
            );
        } else {
            eprintln!(
                "systop: mimalloc hard cap requested ({} MiB) but {} node reservation(s) \
                 failed (only {} MiB reserved) — leaving disallow_os_alloc OFF to avoid \
                 aborting the daemon.",
                total / (1024 * 1024),
                failures,
                reserved / (1024 * 1024),
            );
        }
    }
}

#[cfg(all(not(feature = "pmu"), feature = "daemon"))]
fn tune_mimalloc_reserve_per_numa_arenas(_hard_cap_bytes: Option<usize>) {}

#[cfg(feature = "pmu")]
use crate::daemon::pmu::convert::{SliceConvertOptions, convert_pmu_with_filter};
#[cfg(feature = "pmu")]
use crate::daemon::pmu::core::pmu_file::PmuFileReader;
#[cfg(feature = "pmu")]
use crate::daemon::pmu::ps::run_pmu_ps;
#[cfg(feature = "pmu")]
use crate::daemon::pmu::util::parse_time_spec;

#[cfg(all(feature = "pmu", feature = "module"))]
mod bench;
#[cfg(feature = "daemon")]
mod daemon;
#[cfg(feature = "top")]
mod snapshot;
#[cfg(feature = "top")]
mod top;

// New framework and collector modules
mod cli;
pub mod collector;
pub mod framework;

#[cfg_attr(
    not(any(feature = "top", feature = "pmu", feature = "daemon")),
    allow(unused_variables, unreachable_code)
)]
fn main() {
    raise_nofile_limit();
    tune_mimalloc_arena_reserve();
    tune_mimalloc_purge();
    // Per-NUMA arena reservation is deferred to `daemon start`, which is
    // the only path that spawns the PMU reader threads and can read the
    // optional `[common].arena_max_mb` hard-cap budget from the config.

    let cli = Cli::parse();
    let _interval = cli.interval;

    let result: Result<(), Box<dyn std::error::Error>> = match cli.command {
        #[cfg(feature = "top")]
        None | Some(Commands::Home) => run_homepage(_interval).map_err(|e| e.into()),
        #[cfg(not(feature = "top"))]
        None => {
            eprintln!(
                "systop: built without the 'top' feature; no default subcommand available.\n\
                 Try `systop --help` to see compiled-in subcommands."
            );
            exit(0);
        }
        #[cfg(feature = "top")]
        Some(Commands::Cpu { per_page }) => {
            top::cpu::run(_interval, per_page).map_err(|e| e.into())
        }
        #[cfg(feature = "top")]
        Some(Commands::Mem) => top::mem::run(_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Vmm) => top::vmm::run(_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Irq { softirq, cpu }) => {
            top::irq::run(_interval, softirq, cpu).map_err(|e| e.into())
        }
        #[cfg(feature = "top")]
        Some(Commands::Net) => top::net::run(_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Io) => top::io::run(_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Msr) => top::msr::run(_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Topo) => top::topo::run(_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Numa {
            numa_top_n,
            numa_proc_interval,
        }) => run_numa(_interval, numa_top_n, numa_proc_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Cgroup { top_n }) => top::cg::run(_interval, top_n).map_err(|e| e.into()),
        #[cfg(all(feature = "top", feature = "ebpf"))]
        Some(Commands::Lat) => top::lat::run(_interval).map_err(|e| e.into()),
        #[cfg(feature = "top")]
        Some(Commands::Snapshot {
            output,
            format,
            top_n,
            stacks,
            repeat,
            interval,
            dir,
        }) => match snapshot::format::Format::parse(&format) {
            None => Err(format!("invalid --format '{}' (text/json/both)", format).into()),
            Some(fmt) => snapshot::run(&snapshot::RunOptions {
                output,
                format: fmt,
                top_n,
                include_stacks: stacks,
                repeat,
                interval,
                default_dir: dir,
            })
            .map_err(|e| e.into()),
        },
        #[cfg(feature = "daemon")]
        Some(Commands::Daemon { action }) => {
            run_daemon_cmd(action, _interval).map_err(|e| e.into())
        }
        #[cfg(feature = "pmu")]
        Some(Commands::Pmu { action }) => run_pmu_cmd(action).map_err(|e| e.into()),
        #[cfg(feature = "timeline")]
        Some(Commands::Timeline {
            input,
            config,
            taskstate,
            pid,
            tid,
            from,
            to,
            output,
        }) => {
            let result = (|| -> anyhow::Result<()> {
                let (input, taskstate) = resolve_timeline_inputs(input, config, taskstate)?;
                let (from_ns, to_ns) = resolve_window(&from, to.as_deref())?;
                let taskstate = taskstate.ok_or_else(|| {
                    anyhow::anyhow!("timeline needs --taskstate <file> or [timeline] in --config")
                })?;
                daemon::timeline::export_pair(&input, &taskstate, pid, tid, from_ns, to_ns, &output)
            })();
            result.map_err(|e| e.into())
        }
        #[cfg(all(feature = "pmu", feature = "module"))]
        Some(Commands::Bench {
            filter,
            warmup,
            iterations,
            modules_only,
        }) => bench::run_benchmarks(filter, warmup, iterations, modules_only).map_err(|e| e.into()),
        #[cfg(feature = "module")]
        Some(Commands::Replay {
            file,
            from,
            to,
            trigger_log,
            markers,
        }) => run_replay_cmd(
            &file,
            from.as_deref(),
            to.as_deref(),
            trigger_log.as_deref(),
            markers.as_deref(),
        )
        .map_err(|e| e.into()),
    };

    if let Err(e) = result {
        eprintln!("Error: {}", e);
        exit(1);
    }
}

/// Run the homepage in homepage mode with sub-module launching
#[cfg(feature = "top")]
fn run_homepage(tick: u64) -> anyhow::Result<()> {
    let mut runner = top::home::build_home_runner(tick)?;

    // Sub-modules are native Collector/View pairs, constructed lazily on first
    // launch (add_submodule defers the factory until the module becomes active),
    // so startup only opens the homepage's file descriptors (otherwise 12
    // modules exhaust ulimit -n 1024).
    runner.add_submodule("cpu", top::cpu::factory());
    runner.add_submodule("mem", top::mem::factory());
    runner.add_submodule("vmm", top::vmm::factory(tick));
    runner.add_submodule("irq", top::irq::factory());
    runner.add_submodule("net", top::net::factory());
    runner.add_submodule("io", top::io::factory(tick));
    runner.add_submodule("msr", top::msr::factory());
    runner.add_submodule("numa", top::numa::factory());
    runner.add_submodule("topo", top::topo::factory());
    runner.add_submodule("cg", top::cg::factory());
    #[cfg(feature = "ebpf")]
    runner.add_submodule("lat", top::lat::factory());

    runner.run()
}

/// Run the NUMA monitoring module
#[cfg(feature = "top")]
fn run_numa(tick: u64, top_n: usize, proc_interval: u32) -> anyhow::Result<()> {
    top::numa::run(tick, top_n, proc_interval)
}

/// Determine the best PID file path based on user permissions
#[cfg(feature = "daemon")]
fn default_pid_file() -> PathBuf {
    PathBuf::from("/var/run/systop.pid")
}

/// Determine the best output directory based on user permissions
#[cfg(feature = "daemon")]
fn default_output_dir() -> PathBuf {
    PathBuf::from("/var/log/systop")
}

#[cfg(feature = "daemon")]
fn run_daemon_cmd(action: DaemonAction, _interval_ms: u64) -> anyhow::Result<()> {
    // Dry-run is permitted without root: it surfaces the missing
    // privilege as a blocker in its own report rather than bailing.
    if !matches!(action, DaemonAction::Dryrun { .. }) && unsafe { libc::geteuid() } != 0 {
        bail!("systop daemon requires root privileges. Please run with sudo or as root.");
    }
    let pid_file = default_pid_file();

    match action {
        DaemonAction::Start {
            config,
            foreground,
            clean,
        } => {
            let toml_config = daemon::load_toml_config(&config)?;

            // Reserve per-NUMA mimalloc arenas before `start_daemon`
            // spawns worker threads. A non-zero `[common].arena_max_mb`
            // is split equally across NUMA nodes and arms the hard cap.
            //
            // Live DWARF unwind is incompatible with the hard cap: it
            // allocates stack copies + callchain storage while processing
            // each sample, and with `disallow_os_alloc` armed an over-budget
            // allocation fails and — with `panic = "abort"` — kills the
            // daemon. So when `[pmu].live_dwarf_unwind` is enabled the cap
            // is disabled automatically (a warning is printed instead).
            #[cfg(feature = "pmu")]
            let live_dwarf_unwind = toml_config
                .pmu()
                .and_then(|p| p.live_dwarf_unwind)
                .unwrap_or(false);
            #[cfg(not(feature = "pmu"))]
            let live_dwarf_unwind = false;

            let arena_cap_bytes = if live_dwarf_unwind {
                eprintln!(
                    "systop: [pmu].live_dwarf_unwind is enabled — ignoring \
                     [common].arena_max_mb: the hard arena cap would abort \
                     the daemon when DWARF unwind allocations exceed the budget."
                );
                None
            } else {
                toml_config
                    .common()
                    .and_then(|c| c.arena_max_mb)
                    .filter(|&mb| mb > 0)
                    .map(|mb| (mb as usize) * 1024 * 1024)
            };
            tune_mimalloc_reserve_per_numa_arenas(arena_cap_bytes);

            let config = daemon::DaemonConfig::from_toml(
                &toml_config,
                daemon::config::DaemonStartOptions {
                    config_path: config,
                    pid_file,
                    foreground,
                    clean,
                    default_output_dir: default_output_dir(),
                },
            )?;

            daemon::start_daemon(config)
        }
        DaemonAction::Stop { force } => daemon::stop_daemon(
            &pid_file,
            if force {
                daemon::StopMode::Force
            } else {
                daemon::StopMode::Graceful
            },
        ),
        DaemonAction::Status => daemon::daemon_status(&pid_file),
        DaemonAction::Dryrun { config, json } => daemon::run_dryrun(&config, json),
    }
}

/// Handle replay subcommand
#[cfg(feature = "module")]
fn run_replay_cmd(
    file: &PathBuf,
    from: Option<&str>,
    to: Option<&str>,
    trigger_log: Option<&std::path::Path>,
    markers: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    daemon::run_replay_with_markers(file.as_path(), from, to, trigger_log, markers)
}

/// Handle PMU subcommands
#[cfg(feature = "pmu")]
fn run_pmu_cmd(action: PmuAction) -> anyhow::Result<()> {
    // Initialize logging for convert commands
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp_millis()
        .try_init()
        .ok();

    match action {
        PmuAction::Flame {
            input,
            output,
            folded,
            collapse_only,
            pid,
            tid,
            kernel,
            jit,
            all,
            addrs,
            event_filter,
            title,
            subtitle,
            width,
            height,
            minwidth,
            fonttype,
            fontsize,
            fontwidth,
            countname,
            nametype,
            colors,
            bgcolors,
            hash,
            reverse,
            inverted,
            flamechart,
            total,
            factor,
            notes,
            ext,
            ext_buckets,
        } => {
            use crate::daemon::pmu::flame;
            flame::run_cli(flame::FlameCli {
                input,
                output,
                folded,
                collapse_only,
                pid,
                tid,
                kernel,
                jit,
                all,
                addrs,
                event_filter,
                title,
                subtitle,
                width,
                height,
                minwidth,
                fonttype,
                fontsize,
                fontwidth,
                countname,
                nametype,
                colors,
                bgcolors,
                hash,
                reverse,
                inverted,
                flamechart,
                total,
                factor,
                notes,
                ext,
                ext_buckets,
            })
        }
        PmuAction::Convert {
            input,
            output,
            config,
            from,
            to,
            cpus,
            numa,
            exclude,
        } => {
            let input = resolve_pmu_input(input, config)?;
            let output_path = output.unwrap_or_else(|| {
                let stem = input
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("output");
                let parent = input.parent().unwrap_or(std::path::Path::new("."));
                parent.join(format!("{}.perf.data", stem))
            });

            let probe_reader = PmuFileReader::open(&input)?;
            let probe_samples = probe_reader.total_samples();

            let (from_ns, to_ns) = resolve_window(&from, to.as_deref())?;

            let cpu_filter = resolve_cpu_filter(cpus.as_deref(), numa.as_deref())?;
            let exclude_pids: Option<std::collections::HashSet<u32>> = match exclude.as_deref() {
                // parse_pid_list already names the offending field and the
                // offending value, so no extra context is layered on here.
                Some(s) => Some(
                    crate::daemon::pmu::util::parse_pid_list(s)?
                        .into_iter()
                        .collect(),
                ),
                None => None,
            };

            println!("Converting: {:?} → {:?}", input, output_path);
            println!("  Source:   {} samples", probe_samples);
            println!("  Window:   from {} ns  to {} ns (ktime)", from_ns, to_ns);
            if let Some(ref cf) = cpu_filter {
                let mut sorted: Vec<u32> = cf.iter().copied().collect();
                sorted.sort();
                println!("  Filtering CPUs: {:?}", sorted);
            }
            if let Some(ref ex) = exclude_pids {
                let mut sorted: Vec<u32> = ex.iter().copied().collect();
                sorted.sort();
                println!("  Excluding PIDs: {:?}", sorted);
            }

            let options = SliceConvertOptions {
                from_ns: Some(from_ns),
                to_ns: Some(to_ns),
                cpu_filter,
                exclude_pids,
            };

            let stats = convert_pmu_with_filter(&input, &output_path, &options)?;

            if stats.samples_written == 0 {
                let to_display = to.as_deref().unwrap_or("<default: --from + 1 minute>");
                eprintln!("WARNING: 0 samples in the specified window [{from}, {to_display}]");
            }
            println!(
                "Done: {} samples, {} processes, {} maps → {:?}",
                stats.samples_written, stats.procs_written, stats.maps_written, output_path
            );
            println!(
                "Output: {:?} ({})",
                output_path,
                format_convert_size(stats.output_size)
            );
            println!();
            println!("Analyze with:");
            println!("  perf report -i {:?}", output_path);
            // `--ext` is the recommended path: it adds the per-CPU and
            // time-window panels, so the graph can answer "which CPU" and
            // "when" as well as "what". `pmu flame` needs a real file (it
            // has no stdin mode), hence the explicit `perf script` step.
            println!("  perf script -i {:?} > perf.script", output_path);
            println!("  systop pmu flame -i perf.script --ext -o flame.svg");
            println!(
                "  (--ext is recommended: per-CPU + time-window panels. \
                 Drop it for a plain flame graph,\n   \
                 add --folded if the input is already collapsed.)"
            );

            Ok(())
        }
        PmuAction::Ps {
            input,
            config,
            from,
            to,
            samples,
            dump,
            format,
            filter,
            sort,
            limit,
            cpus,
            numa,
        } => {
            let input = resolve_pmu_input(input, config)?;
            let (from_ns, to_ns) = resolve_window(&from, Some(to.as_str()))?;

            let cpu_filter = resolve_cpu_filter(cpus.as_deref(), numa.as_deref())?;

            let with_samples = if samples {
                eprint!(
                    "WARNING: --samples scans all ring buffer chunks, which is expensive for large files.\n\
                     Continue? [y/N] "
                );
                use std::io::BufRead;
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                let answer = line.trim().to_lowercase();
                if answer != "y" && answer != "yes" {
                    println!("Aborted.");
                    return Ok(());
                }
                true
            } else {
                false
            };

            if dump {
                crate::daemon::pmu::ps::run_pmu_ps_dump(
                    &input,
                    &format,
                    filter.as_deref(),
                    &sort,
                    limit,
                    from_ns,
                    to_ns,
                    with_samples,
                    cpu_filter.as_ref(),
                )
            } else {
                run_pmu_ps(&input, from_ns, to_ns, with_samples, cpu_filter.as_ref())
            }
        }
        PmuAction::View { input, config } => {
            let input = resolve_pmu_input(input, config)?;
            crate::daemon::pmu::view::viewer::run_pmu_viewer(&input)
        }
    }
}

/// Resolve the CLI time window shared by `timeline`, `pmu convert`, and `pmu ps`.
///
/// A missing `--to` defaults to one minute after `--from`; overflow is an
/// error rather than a silently clamped timestamp.
///
/// # Errors
///
/// Returns an error when an endpoint cannot be parsed, the default window
/// overflows `u64`, or the window is empty or inverted.
#[cfg(feature = "pmu")]
fn resolve_window(from: &str, to: Option<&str>) -> anyhow::Result<(u64, u64)> {
    const DEFAULT_WINDOW_NS: u64 = 60_000_000_000;
    let from_ns = parse_time_spec(from)?;
    let to_ns = match to {
        Some(to) => parse_time_spec(to)?,
        None => from_ns
            .checked_add(DEFAULT_WINDOW_NS)
            .ok_or_else(|| anyhow::anyhow!("time window overflow"))?,
    };
    anyhow::ensure!(
        from_ns < to_ns,
        "--from ({}) is later than --to ({}); the time window is inverted",
        from,
        to.unwrap_or("<default: --from + 1 minute>")
    );
    Ok((from_ns, to_ns))
}

/// Resolve `--cpus` and `--numa` into a unified CPU filter set.
/// If both are specified, the union is used. If neither, returns None.
#[cfg(feature = "pmu")]
fn resolve_cpu_filter(
    cpus: Option<&str>,
    numa: Option<&str>,
) -> anyhow::Result<Option<std::collections::HashSet<u32>>> {
    let mut cpu_set: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut has_filter = false;

    if let Some(s) = cpus {
        let list = collector::sysfs::parse_cpu_list(s)?;
        cpu_set.extend(list);
        has_filter = true;
    }

    if let Some(s) = numa {
        let numa_mapping = collector::sysfs::detect_numa_cpu_mapping()?;
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let node_id: usize = part
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid NUMA node id: {:?}", part))?;
            let found = numa_mapping.iter().find(|(nid, _)| *nid == node_id);
            match found {
                Some((_, node_cpus)) => cpu_set.extend(node_cpus.iter().copied()),
                None => anyhow::bail!("NUMA node {} not found on this system", node_id),
            }
        }
        has_filter = true;
    }

    Ok(if has_filter { Some(cpu_set) } else { None })
}

#[cfg(feature = "pmu")]
fn format_convert_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

/// Resolve the input .pmu file path for `pmu convert` / `slice` / `ps`.
///
/// Precedence:
///   1. If the user passes `--input`, use it directly.
///   2. Otherwise, load the TOML config file (explicit `--config <path>`, or
///      the default `./config.toml` when unset) and try:
///        a. the `[pmu].output` setting (explicit file path), if present;
///        b. otherwise, the newest `pmu-*.pmu` file in `[common].output_dir`
///           (excluding NUMA shard suffixes like `-n0.pmu`).
///
/// Returns an error with a clear, actionable message when every lookup
/// Read `[common].output_dir` from an already loaded daemon config.
#[cfg(feature = "pmu")]
fn common_output_dir(toml: &daemon::config::DaemonTomlConfig) -> Option<PathBuf> {
    toml.common()
        .and_then(|common| common.output_dir.as_ref())
        .map(PathBuf::from)
}

/// step fails (no --input, no config file, or no .pmu files on disk).
#[cfg(feature = "timeline")]
fn resolve_timeline_inputs(
    input: Option<PathBuf>,
    config: Option<PathBuf>,
    taskstate: Option<PathBuf>,
) -> anyhow::Result<(PathBuf, Option<PathBuf>)> {
    if let Some(path) = config.as_ref() {
        let toml = daemon::load_toml_config(path)
            .map_err(|error| anyhow::anyhow!("failed to load config {:?}: {}", path, error))?;
        let output_dir = common_output_dir(&toml);
        let taskstate = match taskstate {
            Some(path) => Some(path),
            None => {
                let dir = output_dir.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "timeline --config needs [common].output_dir or an explicit --taskstate"
                    )
                })?;
                Some(find_latest_timeline_file(dir)?)
            }
        };
        let input = resolve_pmu_input(input, config)?;
        return Ok((input, taskstate));
    }
    Ok((resolve_pmu_input(input, config)?, taskstate))
}

#[cfg(feature = "pmu")]
fn resolve_pmu_input(input: Option<PathBuf>, config: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(path) = input {
        return Ok(path);
    }

    // Determine config file path (explicit > ./config.toml default).
    let config_path = config.unwrap_or_else(|| PathBuf::from("config.toml"));
    if !config_path.exists() {
        anyhow::bail!(
            "no --input provided and config file {:?} not found; \
             pass --input <file> or --config <path>",
            config_path,
        );
    }

    let toml_config = daemon::load_toml_config(&config_path)
        .map_err(|e| anyhow::anyhow!("failed to load config {:?}: {}", config_path, e))?;

    // 1. Explicit [pmu].output wins.
    if let Some(explicit) = toml_config.pmu().and_then(|p| p.output.clone()) {
        let path = PathBuf::from(explicit);
        if path.exists() {
            println!("Using input from config [pmu].output: {:?}", path);
            return Ok(path);
        }
        anyhow::bail!(
            "[pmu].output in {:?} points to {:?} which does not exist",
            config_path,
            path,
        );
    }

    // 2. Fall back to newest pmu-*.pmu in [common].output_dir.
    let output_dir = common_output_dir(&toml_config).ok_or_else(|| {
        anyhow::anyhow!(
            "no --input provided, config {:?} has neither [pmu].output nor [common].output_dir",
            config_path,
        )
    })?;

    let latest = find_latest_pmu_file(&output_dir)?;
    println!("Using latest .pmu in {:?}: {:?}", output_dir, latest);
    Ok(latest)
}

/// Find the newest `pmu-*.pmu` file in `dir`, excluding NUMA shard files
/// (which have an extra `-nN` suffix before the extension).
///
/// Returns an error if `dir` does not exist, cannot be read, or contains
/// no matching `.pmu` files.
#[cfg(feature = "pmu")]
fn find_latest_stamped_file(
    dir: &PathBuf,
    prefix: &str,
    ext: &str,
    hint: &str,
) -> anyhow::Result<PathBuf> {
    if !dir.exists() {
        anyhow::bail!("output_dir {:?} does not exist", dir);
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|e| anyhow::anyhow!("failed to read dir {:?}: {}", dir, e))?;
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some(ext) {
            continue;
        }
        let stem = match path.file_stem().and_then(|s| s.to_str()) {
            Some(s) => s,
            None => continue,
        };
        if !stem.starts_with(prefix) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
        {
            candidates.push((mtime, path));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates
        .into_iter()
        .next()
        .map(|(_, p)| p)
        .ok_or_else(|| anyhow::anyhow!("no {prefix}*.{ext} files found in {:?}; {hint}", dir))
}

#[cfg(feature = "pmu")]
fn find_latest_pmu_file(dir: &PathBuf) -> anyhow::Result<PathBuf> {
    find_latest_stamped_file(dir, "pmu-", "pmu", "start the daemon first or pass --input")
}

#[cfg(feature = "timeline")]
fn find_latest_timeline_file(dir: &PathBuf) -> anyhow::Result<PathBuf> {
    find_latest_stamped_file(
        dir,
        "timeline-",
        "taskstate",
        "start the daemon first or pass --taskstate",
    )
}

#[cfg(all(test, feature = "pmu"))]
mod tests {
    use super::*;

    #[cfg(feature = "module")]
    #[test]
    fn bench_module_options_and_invalid_iterations() {
        let cli = Cli::try_parse_from([
            "systop",
            "bench",
            "--modules-only",
            "--filter",
            "homepage",
            "--iterations",
            "100",
        ])
        .unwrap();
        assert!(matches!(cli.command, Some(Commands::Bench {
            modules_only: true,
            iterations: 100,
            filter: Some(ref f),
            ..
        }) if f == "homepage"));
        assert!(Cli::try_parse_from(["systop", "bench", "--iterations", "0"]).is_err());
    }

    #[cfg(feature = "timeline")]
    #[test]
    fn timeline_parses_window_and_rejects_zero_pid() {
        let args = [
            "systop",
            "timeline",
            "--input",
            "test.pmu",
            "--pid",
            "123",
            "--from",
            "2026-01-01 00:00:00",
            "--output",
            "test.svg",
        ];
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Some(Commands::Timeline {
                pid: 123,
                to: None,
                ..
            })
        ));
        let mut invalid = args;
        invalid[5] = "0";
        assert!(Cli::try_parse_from(invalid).is_err());
    }

    #[test]
    fn pmu_convert_allows_missing_to() {
        let cli = Cli::try_parse_from([
            "systop",
            "pmu",
            "convert",
            "--input",
            "test.pmu",
            "--from",
            "2026-01-01 00:00:00",
        ])
        .unwrap();

        let Some(Commands::Pmu {
            action: PmuAction::Convert { from, to, .. },
        }) = cli.command
        else {
            panic!("expected pmu convert command");
        };

        assert_eq!(from, "2026-01-01 00:00:00");
        assert_eq!(to, None);
    }

    #[test]
    fn resolve_window_defaults_to_one_minute_and_rejects_bad_ranges() {
        let from = "2026-01-01 00:00:00";
        let (start, end) = resolve_window(from, None).unwrap();
        assert_eq!(end - start, 60_000_000_000);
        assert!(resolve_window(from, Some(from)).is_err());
        assert!(resolve_window(from, Some("2025-12-31 23:59:59")).is_err());
        assert!(resolve_window("not-a-time", None).is_err());
    }
}
