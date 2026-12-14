use clap::{Parser, Subcommand};
#[cfg(any(feature = "top", feature = "pmu", feature = "daemon"))]
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "systop")]
#[command(about = "Low-overhead continuous profiler in one static binary", long_about = None)]
#[command(version, disable_version_flag = true)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Commands>,

    /// Refresh interval in milliseconds (for homepage mode)
    #[arg(short, long, default_value_t = 1000)]
    pub(crate) interval: u64,

    /// Print version
    #[arg(short = 'v', long = "version", action = clap::ArgAction::Version)]
    pub(crate) version: Option<bool>,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// System overview homepage (default when no subcommand)
    #[cfg(feature = "top")]
    Home,
    /// Display CPU usage statistics for each CPU core
    #[cfg(feature = "top")]
    Cpu {
        /// Number of CPUs to display per page
        #[arg(short, long)]
        per_page: Option<usize>,
    },
    /// Display NUMA memory usage statistics
    #[cfg(feature = "top")]
    Mem,
    /// Virtual Machine Monitor - Monitor KVM/QEMU virtual machines
    #[cfg(feature = "top")]
    Vmm,
    /// Monitor hardware and software interrupts
    #[cfg(feature = "top")]
    Irq {
        /// Show soft interrupt statistics instead of hardware interrupts
        #[arg(short, long)]
        softirq: bool,
        /// Filter by CPU list (e.g. "3-9,16,32-34"). Only count interrupts on specified CPUs.
        #[arg(short, long)]
        cpu: Option<String>,
    },
    /// Monitor network interfaces and protocol statistics
    #[cfg(feature = "top")]
    Net,
    /// Monitor block device IO statistics
    #[cfg(feature = "top")]
    Io,
    /// Monitor NUMA topology, memory distribution, and access statistics
    #[cfg(feature = "top")]
    Numa {
        /// Number of top processes to track for NUMA memory distribution (5-100)
        #[arg(long, default_value_t = 20)]
        numa_top_n: usize,

        /// Ticks between per-process numa_maps scans. Each scan walks the page
        /// table of the top-N processes, so larger values are much cheaper.
        #[arg(long, default_value_t = 10)]
        numa_proc_interval: u32,
    },
    /// Monitor CPU performance counters (IPC, cache miss, branch miss, etc.)
    #[cfg(feature = "top")]
    Msr,
    /// Show CPU hardware topology tree (Socket/NUMA/Die/CCX/Core/Thread + caches)
    #[cfg(feature = "top")]
    Topo,
    /// Monitor cgroups / containers (CPU, throttle, memory, OOM)
    #[cfg(feature = "top")]
    Cgroup {
        /// Maximum number of active cgroups to display (10-500)
        #[arg(long, default_value_t = 100)]
        top_n: usize,
    },
    /// Monitor latency distributions (block IO + run queue, via eBPF)
    #[cfg(all(feature = "top", feature = "ebpf"))]
    Lat,
    /// Capture a one-shot diagnostic snapshot (PSI, top procs, cgroups, stacks)
    #[cfg(feature = "top")]
    Snapshot {
        /// Output file base path; use "-" for stdout (default: <dir>/snapshot-<ts>)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Output format: text, json, or both
        #[arg(long, default_value = "both")]
        format: String,
        /// Number of top processes / cgroups to capture
        #[arg(long, default_value_t = 20)]
        top_n: usize,
        /// Capture D-state process kernel stacks (needs root/CAP_SYS_ADMIN)
        #[arg(long, default_value_t = false)]
        stacks: bool,
        /// Number of consecutive snapshots to take
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// Seconds between snapshots / sampling interval
        #[arg(long, default_value_t = 1.0)]
        interval: f64,
        /// Output directory when --output is not given
        #[arg(long, default_value = "/data/systop/snapshots")]
        dir: PathBuf,
    },
    /// Run as background daemon for continuous data collection
    #[cfg(feature = "daemon")]
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// PMU data tools (convert .pmu files to perf.data)
    #[cfg(feature = "pmu")]
    Pmu {
        #[command(subcommand)]
        action: PmuAction,
    },
    /// Export a process/thread scheduling timeline as an interactive SVG
    #[cfg(feature = "timeline")]
    Timeline {
        /// Input .pmu file; resolved from --config when omitted
        #[arg(short, long)]
        input: Option<PathBuf>,
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Pair a sparse long-wait .taskstate recording with the PMU input
        #[arg(long)]
        taskstate: Option<PathBuf>,
        /// Process TGID to inspect
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        pid: u32,
        /// Restrict the report to a thread
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        tid: Option<u32>,
        /// Start time: local YYYY-MM-DD HH:MM:SS[.mmm]
        #[arg(long)]
        from: String,
        /// End time (default: 60 seconds after --from)
        #[arg(long)]
        to: Option<String>,
        /// Output SVG path
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Run built-in performance benchmarks for all collection modules
    #[cfg(all(feature = "pmu", feature = "module"))]
    Bench {
        /// Filter benchmarks by name (case-insensitive substring match)
        #[arg(short, long)]
        filter: Option<String>,

        /// Number of warmup iterations before measurement
        #[arg(short, long, default_value_t = 3)]
        warmup: u64,

        /// Number of measurement iterations
        #[arg(
            short = 'n',
            long,
            default_value_t = 10,
            value_parser = clap::value_parser!(u64).range(1..=u32::MAX as u64)
        )]
        iterations: u64,

        /// Measure real module collection costs only (no PMU or file-write benchmarks)
        #[arg(long)]
        modules_only: bool,
    },
    /// Replay historical data from a recorded file
    #[cfg(feature = "module")]
    Replay {
        /// Path to the data file to replay
        file: PathBuf,
        /// Start time filter (format: "YYYY-MM-DD HH:MM:SS")
        #[arg(long)]
        from: Option<String>,
        /// End time filter (format: "YYYY-MM-DD HH:MM:SS")
        #[arg(long)]
        to: Option<String>,
        /// trigger.log to overlay as event markers (default: sibling of <file>)
        #[arg(long)]
        trigger_log: Option<PathBuf>,
        /// snapshots directory to overlay as markers (default: <file dir>/snapshots)
        #[arg(long)]
        markers: Option<PathBuf>,
    },
}

#[cfg(feature = "daemon")]
#[derive(Subcommand)]
pub(crate) enum DaemonAction {
    /// Start the daemon.
    /// All settings are configured via a TOML config file (--config).
    /// Use --foreground or --clean to override specific settings from CLI.
    ///
    /// PMU file lifecycle:
    ///   * Default: reuse the newest `pmu-*.pmu` under
    ///     `[common].output_dir`, appending to it across restarts.
    ///   * `--clean`: delete history first, then create a fresh file.
    ///   * If a candidate file is found but its on-disk header is
    ///     incompatible with the current config (or the file is
    ///     truncated/corrupt), daemon refuses to start; rerun with
    ///     `--clean` to discard history and start over.
    Start {
        /// Path to TOML configuration file (required).
        /// All daemon settings are configured via this file.
        #[arg(short, long)]
        config: PathBuf,
        /// Run in foreground (don't daemonize). Overrides config file setting.
        #[arg(short, long)]
        foreground: bool,
        /// Clean existing data and log files in the output directory before starting.
        /// Without this flag, the newest `pmu-*.pmu` under
        /// `[common].output_dir` is reused (appending to history). With
        /// it, all `.dat`, `.pmu`, `systop.log` and `trigger.log*`
        /// files are deleted first, then a fresh file is created.
        /// Overrides config file setting.
        #[arg(long)]
        clean: bool,
    },
    /// Stop the running daemon
    Stop {
        /// Kill immediately with SIGKILL instead of asking the daemon to
        /// shut down cleanly.
        ///
        /// Skips the flush the daemon normally performs on exit: module
        /// recordings lose the block still being assembled, and the newest
        /// `.pmu` samples may not be indexed. The `.pmu` samples themselves
        /// survive — the file is mmap(MAP_SHARED), so the kernel writes the
        /// pages back regardless of how the process died.
        #[arg(long)]
        force: bool,
    },
    /// Show daemon status
    Status,
    /// Validate the environment and estimate resource usage
    /// (focus: disk space) without actually starting the daemon.
    Dryrun {
        /// Path to TOML configuration file (required).
        #[arg(short, long)]
        config: PathBuf,
        /// Emit the dry-run report as a JSON document on stdout
        /// (suppresses the human-readable text output).
        #[arg(long)]
        json: bool,
    },
}

#[cfg(feature = "pmu")]
#[derive(Subcommand)]
pub(crate) enum PmuAction {
    /// Convert .pmu files to perf.data format for analysis with `perf report`
    Convert {
        /// Input .pmu file path.
        /// If omitted, resolved from the config file (--config): first `[pmu].output`,
        /// then the newest `pmu-*.pmu` file in `[common].output_dir`.
        #[arg(short, long)]
        input: Option<PathBuf>,
        /// Output perf.data file path (default: <input>.perf.data)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Path to TOML configuration file used to resolve --input when omitted.
        /// Defaults to ./config.toml if not specified.
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Start of the export window (required). Format: "YYYY-MM-DD HH:MM:SS[.mmm]"
        #[arg(long)]
        from: String,
        /// End of the export window. Defaults to 1 minute after --from.
        /// Format: "YYYY-MM-DD HH:MM:SS[.mmm]"
        #[arg(long)]
        to: Option<String>,
        /// CPU list to filter (e.g. "0,1,4-7")
        #[arg(long)]
        cpus: Option<String>,
        /// NUMA node list to filter (e.g. "0,1"). Expands to the CPUs belonging to those nodes.
        #[arg(long)]
        numa: Option<String>,
        /// Drop samples from these task ids (comma-separated, e.g. "1234,5678").
        ///
        /// Matches both process ids and thread ids: excluding a PID also drops
        /// all of its threads. Excluded tasks emit no COMM/MMAP records either.
        /// Ranges are not accepted — list ids individually.
        #[arg(long, value_name = "PIDS")]
        exclude: Option<String>,
    },

    /// Interactive process analysis from .pmu file (TUI)
    Ps {
        /// Input .pmu file path.
        /// If omitted, resolved from the config file (--config): first `[pmu].output`,
        /// then the newest `pmu-*.pmu` file in `[common].output_dir`.
        #[arg(long)]
        input: Option<PathBuf>,
        /// Path to TOML configuration file used to resolve --input when omitted.
        /// Defaults to ./config.toml if not specified.
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Start time: absolute "YYYY-MM-DD HH:MM:SS"
        #[arg(long)]
        from: String,
        /// End time: absolute "YYYY-MM-DD HH:MM:SS"
        #[arg(long)]
        to: String,
        /// Scan ring buffer samples to collect per-PID sample counts.
        /// This is expensive for large files and requires user confirmation.
        #[arg(long)]
        samples: bool,
        /// Non-interactive dump mode: print the process table and exit.
        /// Disables the TUI. Intended for automation / scripted testing.
        #[arg(long)]
        dump: bool,
        /// Output format for --dump. Default: text.
        #[arg(long, value_parser = ["text", "json"], default_value = "text")]
        format: String,
        /// Filter predicate (evaluated on --dump only). Supported forms:
        ///   pid=N            exact PID
        ///   ppid=N           exact parent PID
        ///   comm=STRING      exact command name
        ///   comm~SUBSTR      comm substring match
        ///   status=alive|exited
        ///   min_samples=N    sample_count >= N
        /// Multiple predicates comma-separated (AND semantics).
        #[arg(long)]
        filter: Option<String>,
        /// Sort key for --dump. Default: samples (descending).
        #[arg(long, value_parser = ["samples", "pid", "comm", "fork_time", "ppid"], default_value = "samples")]
        sort: String,
        /// Limit output to the first N rows (after sort). 0 = no limit.
        #[arg(long, default_value_t = 0)]
        limit: usize,
        /// CPU list to filter (e.g. "0,1,4-7"). Only count samples on specified CPUs.
        #[arg(long)]
        cpus: Option<String>,
        /// NUMA node list to filter (e.g. "0,1"). Expands to the CPUs belonging to those nodes.
        #[arg(long)]
        numa: Option<String>,
    },

    /// Render a flame graph SVG from `perf script` output.
    ///
    /// Self-contained port of `stackcollapse-perf.pl | flamegraph.pl`; no Perl
    /// or FlameGraph checkout needed. Frame geometry, colors, titles and labels
    /// are byte-identical to the Perl pipeline. (The `<g>` element *order*
    /// differs: flamegraph.pl emits frames in randomized Perl hash order, so
    /// even two of its own runs disagree; this port is deterministic.)
    Flame {
        /// Input file: `perf script` output, or folded stacks with --folded.
        #[arg(short, long)]
        input: PathBuf,
        /// Output path. Defaults to <input>.svg; use "-" for stdout.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Input is already-collapsed folded stacks ("a;b;c 123" per line).
        #[arg(long)]
        folded: bool,
        /// Emit folded stacks instead of SVG (same output as stackcollapse-perf.pl).
        #[arg(long)]
        collapse_only: bool,

        // --- stackcollapse-perf.pl options ---
        /// Include the PID with process names.
        #[arg(long)]
        pid: bool,
        /// Include both TID and PID with process names.
        #[arg(long)]
        tid: bool,
        /// Annotate kernel frames with _[k].
        #[arg(long)]
        kernel: bool,
        /// Annotate JIT frames with _[j].
        #[arg(long)]
        jit: bool,
        /// All annotations (--kernel --jit).
        #[arg(long)]
        all: bool,
        /// Include raw addresses where symbols can't be found.
        #[arg(long)]
        addrs: bool,
        /// Only fold this event type. Default: the first event encountered.
        #[arg(long)]
        event_filter: Option<String>,

        // --- flamegraph.pl options ---
        /// Title text (default "Flame Graph").
        #[arg(long)]
        title: Option<String>,
        /// Second level title.
        #[arg(long)]
        subtitle: Option<String>,
        /// Image width in pixels.
        #[arg(long, default_value_t = 1200)]
        width: u32,
        /// Height of each frame in pixels.
        #[arg(long, default_value_t = 16)]
        height: u32,
        /// Omit frames narrower than this: pixels, or a percentage of total
        /// with a trailing "%".
        #[arg(long, default_value = "0.1")]
        minwidth: String,
        /// Font family.
        #[arg(long, default_value = "Verdana")]
        fonttype: String,
        /// Base font size.
        #[arg(long, default_value_t = 12.0)]
        fontsize: f64,
        /// Average character width relative to font size.
        #[arg(long, default_value_t = 0.59)]
        fontwidth: f64,
        /// Count type label.
        #[arg(long, default_value = "samples")]
        countname: String,
        /// Name type label shown on hover.
        #[arg(long, default_value = "Function:")]
        nametype: String,
        /// Color palette.
        #[arg(long, default_value = "hot",
              value_parser = ["hot", "mem", "io", "wakeup", "chain", "java", "js",
                              "perl", "red", "green", "blue", "aqua", "yellow",
                              "purple", "orange"])]
        colors: String,
        /// Background colors: yellow, blue, green, grey, or "#rrggbb".
        #[arg(long)]
        bgcolors: Option<String>,
        /// Color frames by a hash of the function name.
        #[arg(long)]
        hash: bool,
        /// Generate a stack-reversed flame graph.
        #[arg(long)]
        reverse: bool,
        /// Icicle graph (grow downwards).
        #[arg(long)]
        inverted: bool,
        /// Flame chart: sort by time, do not merge stacks.
        #[arg(long)]
        flamechart: bool,
        /// Override the total sample count.
        #[arg(long)]
        total: Option<f64>,
        /// Scale counts by this factor.
        #[arg(long, default_value_t = 1.0)]
        factor: f64,
        /// Add a NOTES comment to the SVG (must not contain < or >).
        #[arg(long)]
        notes: Option<String>,

        // --- interactive extensions ---
        /// Embed a draggable time axis and a clickable CPU heat panel.
        ///
        /// The SVG carries an exact sparse matrix (stack x time bucket x CPU),
        /// so any time-range and CPU-set combination is filtered in the browser
        /// with no server involved, and the counts shown are exact rather than
        /// estimated. Measured cost: ~410 KB of SVG for 336k samples across
        /// 32 CPUs, ~535 KB for 1000 CPUs. Needs raw `perf script` input (not
        /// --folded); the CPU panel additionally needs the `[NNN]` field that
        /// only `perf script -F +cpu` emits, and degrades to a time axis alone
        /// when it is absent.
        #[arg(long)]
        ext: bool,
        /// Time buckets for --ext: higher is finer but larger.
        #[arg(long, default_value_t = 200, value_name = "N")]
        ext_buckets: u32,
    },

    /// Browse a .pmu file interactively (TUI)
    View {
        /// Input .pmu file path.
        /// If omitted, resolved from the config file (--config): first `[pmu].output`,
        /// then the newest `pmu-*.pmu` file in `[common].output_dir`.
        #[arg(short, long)]
        input: Option<PathBuf>,
        /// Path to TOML configuration file used to resolve --input when omitted.
        /// Defaults to ./config.toml if not specified.
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
}
