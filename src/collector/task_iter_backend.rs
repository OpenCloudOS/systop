// BPF Task Iterator backend for process collection
//
// Uses BPF iter/task to enumerate all processes/threads directly from
// kernel task_struct list, replacing /proc/pid directory traversal.
//
// This is faster than procfs because:
//   - Single read() syscall returns all tasks (vs N×M opens/reads for /proc)
//   - No string parsing (binary records directly from kernel)
//   - Atomic snapshot under RCU (consistent view of all tasks)
//
// CO-RE (Compile Once, Run Everywhere):
//   The embedded object is compiled with `-g` (BTF) and uses vmlinux.h field
//   access, so aya's EbpfLoader performs CO-RE relocation against the target
//   kernel's BTF at load time. No hard-coded task_struct offsets.
//
// Requirements: Linux 5.8+ with CONFIG_DEBUG_INFO_BTF
// Falls back gracefully on older kernels.

use super::process_backend::{ProcessBackend, RawProcessData};

// ============================================================================
// Feature-gated implementation
// ============================================================================

#[cfg(feature = "ebpf")]
mod inner {
    use super::*;
    use aya::programs::Iter;
    use aya::{Btf, Ebpf, EbpfLoader};
    use std::io::Read;
    use std::mem;

    // Read buffer size for iter fd (64KB should hold ~682 tasks at 96B each)
    const ITER_READ_BUF_SIZE: usize = 64 * 1024;

    // ========================================================================
    // Embedded BPF ELF object
    // ========================================================================

    /// Pre-compiled BPF ELF object file for task_iter (8-byte aligned for aya).
    #[repr(C, align(8))]
    struct AlignedBpfObj {
        data: [u8; include_bytes!("../../bpf/task_iter.bpf.o").len()],
    }
    static ALIGNED_OBJ: AlignedBpfObj = AlignedBpfObj {
        data: *include_bytes!("../../bpf/task_iter.bpf.o"),
    };
    const BPF_OBJ: &[u8] = &ALIGNED_OBJ.data;

    // ========================================================================
    // TaskIterEntry — must match struct task_iter_entry in task_iter.bpf.c
    // ========================================================================

    /// Binary record produced by BPF iter program (96 bytes).
    /// Layout matches `struct task_iter_entry` in bpf/task_iter.bpf.c exactly.
    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    struct TaskIterEntry {
        pid: u32,         // thread id (tid)
        tgid: u32,        // thread group leader (process id)
        uid: u32,         // real UID
        nice: i32,        // nice value
        utime: u64,       // user CPU time (nsec)
        stime: u64,       // kernel CPU time (nsec)
        start_time: u64,  // monotonic start time (nsec)
        flags: u32,       // task flags (PF_*)
        num_threads: u32, // number of threads (only for group leader)
        comm: [u8; 16],   // command name
        // --- Extended fields ---
        state: u32,       // unused (filled by /proc; field renamed across kernels)
        processor: u32,   // last CPU the task ran on
        gtime: u64,       // guest CPU time (nsec)
        vsize_bytes: u64, // virtual memory size in bytes
        rss_pages: u64,   // RSS in pages (0 if unavailable from BPF)
    }

    const ENTRY_SIZE: usize = mem::size_of::<TaskIterEntry>();

    /// Approximate number of processes (group leaders) via /proc top-level
    /// numeric directory entries. Used only for a completeness sanity check.
    fn count_proc_group_leaders() -> usize {
        std::fs::read_dir("/proc")
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| {
                        e.file_name()
                            .to_str()
                            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    // ========================================================================
    // TaskIterBackend
    // ========================================================================

    pub struct TaskIterBackend {
        /// Loaded eBPF object (owns the Iter program).
        ebpf: Option<Ebpf>,
        /// Whether the backend is available
        is_available: bool,
        /// Reason the backend is unavailable
        unavail_reason: String,
        /// Reusable read buffer for iter fd
        read_buf: Vec<u8>,
    }

    impl Default for TaskIterBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl TaskIterBackend {
        pub fn new() -> Self {
            let mut backend = TaskIterBackend {
                ebpf: None,
                is_available: false,
                unavail_reason: String::new(),
                read_buf: vec![0u8; ITER_READ_BUF_SIZE],
            };

            match backend.init() {
                Ok(()) => {
                    backend.is_available = true;
                    log::info!("Task iter backend initialized successfully");
                }
                Err(e) => {
                    backend.unavail_reason = format!("{:#}", e);
                    log::warn!("Task iter backend not available: {:#}", e);
                }
            }

            backend
        }

        pub fn unavail_reason(&self) -> &str {
            &self.unavail_reason
        }

        fn init(&mut self) -> anyhow::Result<()> {
            // 1. Bump RLIMIT_MEMLOCK for BPF map allocation (kernels < 5.11)
            let rlim = libc::rlimit {
                rlim_cur: libc::RLIM_INFINITY,
                rlim_max: libc::RLIM_INFINITY,
            };
            unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };

            // 2. Load the object; aya performs CO-RE relocation automatically
            //    (requires .BTF in the object + /sys/kernel/btf/vmlinux).
            let mut ebpf = EbpfLoader::new()
                .load(BPF_OBJ)
                .map_err(|e| anyhow::anyhow!("failed to load task_iter BPF object: {e}"))?;

            // 3. Load + probe the iter program.
            {
                let iter: &mut Iter = ebpf
                    .program_mut("dump_task")
                    .ok_or_else(|| {
                        anyhow::anyhow!("program 'dump_task' not found in task_iter object")
                    })?
                    .try_into()
                    .map_err(|e| anyhow::anyhow!("'dump_task' is not an Iter program: {e}"))?;

                let btf = Btf::from_sys_fs().map_err(|e| {
                    anyhow::anyhow!(
                        "cannot load vmlinux BTF: {e} (kernel may be < 5.8 or missing CONFIG_DEBUG_INFO_BTF)"
                    )
                })?;
                iter.load("task", &btf)?;

                // Probe: attach + read all entries, verifying the iterator works
                // AND enumerates a sane number of processes. Some backported BPF
                // iter implementations (e.g. certain 5.4-based kernels) truncate
                // the task list; detecting that here lets us fall back to procfs
                // instead of silently reporting an incomplete process list.
                let probe_entries = {
                    let link_id = iter.attach()?;
                    let link = iter.take_link(link_id)?;
                    let mut file = link.into_file()?;
                    let mut buf = vec![0u8; ITER_READ_BUF_SIZE];
                    let mut entries: Vec<TaskIterEntry> = Vec::new();
                    loop {
                        let n = file.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        let mut off = 0;
                        while off + ENTRY_SIZE <= n {
                            let e: TaskIterEntry = unsafe {
                                std::ptr::read_unaligned(
                                    buf.as_ptr().add(off) as *const TaskIterEntry
                                )
                            };
                            entries.push(e);
                            off += ENTRY_SIZE;
                        }
                    }
                    entries
                };

                if probe_entries.is_empty() {
                    anyhow::bail!("task_iter read probe returned 0 entries");
                }

                let group_leaders = probe_entries.iter().filter(|e| e.pid == e.tgid).count();
                let proc_count = count_proc_group_leaders();
                if proc_count > 0 && group_leaders < proc_count * 3 / 4 {
                    anyhow::bail!(
                        "task_iter enumerated only {group_leaders} of {proc_count} processes \
                         (kernel BPF iter truncates the task list); falling back to procfs"
                    );
                }
                log::debug!(
                    "Probe read {} entries ({} group leaders, /proc has {} processes)",
                    probe_entries.len(),
                    group_leaders,
                    proc_count
                );
            }

            self.ebpf = Some(ebpf);
            Ok(())
        }

        /// Read all task entries via a fresh iter fd.
        fn collect_entries(&mut self) -> anyhow::Result<Vec<TaskIterEntry>> {
            let ebpf = self
                .ebpf
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("task_iter backend not initialized"))?;

            // Attach + create iter fd (both are cheap syscalls; process
            // collection runs on a 60s interval, so per-collect attach is fine).
            let mut file = {
                let iter: &mut Iter = ebpf
                    .program_mut("dump_task")
                    .ok_or_else(|| anyhow::anyhow!("program 'dump_task' not found"))?
                    .try_into()
                    .map_err(|e| anyhow::anyhow!("'dump_task' is not an Iter program: {e}"))?;
                let link_id = iter.attach()?;
                let link = iter.take_link(link_id)?;
                link.into_file()?
            };

            let mut entries = Vec::with_capacity(512);
            let mut total_bytes = 0usize;

            loop {
                let n = file.read(&mut self.read_buf)?;
                if n == 0 {
                    break; // EOF — all tasks enumerated
                }
                total_bytes += n;

                // Parse TaskIterEntry records from the buffer
                let mut offset = 0;
                while offset + ENTRY_SIZE <= n {
                    let entry: TaskIterEntry = unsafe {
                        std::ptr::read_unaligned(
                            self.read_buf.as_ptr().add(offset) as *const TaskIterEntry
                        )
                    };
                    entries.push(entry);
                    offset += ENTRY_SIZE;
                }

                if offset < n {
                    log::warn!(
                        "Task iter: {} leftover bytes after parsing (expected multiple of {})",
                        n - offset,
                        ENTRY_SIZE
                    );
                }
            }

            log::trace!(
                "Task iter: read {} bytes, {} entries",
                total_bytes,
                entries.len()
            );

            Ok(entries)
        }
    }

    impl ProcessBackend for TaskIterBackend {
        fn name(&self) -> &str {
            "task_iter (bpf iter/task)"
        }

        fn available(&self) -> bool {
            self.is_available
        }

        fn collect_raw(&mut self) -> anyhow::Result<Vec<RawProcessData>> {
            if !self.is_available {
                return Err(anyhow::anyhow!(
                    "Task iter backend not available: {}",
                    self.unavail_reason
                ));
            }

            let entries = self.collect_entries()?;

            // Convert to RawProcessData, only keeping group leaders (tgid == pid).
            // NOTE: For process-level view, we intentionally clear cpu_utime_ticks,
            // cpu_stime_ticks, guest_time_ticks, and processor fields. BPF reads
            // per-thread task->utime/stime (individual thread values), while
            // /proc/{pid}/stat returns process-level aggregated values via
            // thread_group_cputime(). Using the per-thread values for the main thread
            // in process view would under-report CPU% for multi-threaded programs.
            // By clearing these fields, supplement_stat will read /proc/{pid}/stat
            // to get the correct aggregated values.
            let mut result = Vec::with_capacity(entries.len());

            for entry in &entries {
                if entry.pid != entry.tgid {
                    continue;
                }
                let mut raw = Self::entry_to_raw(entry);
                // Clear per-thread CPU fields so supplement_stat reads
                // process-level aggregated values from /proc/{pid}/stat
                raw.cpu_utime_ticks = None;
                raw.cpu_stime_ticks = None;
                raw.guest_time_ticks = None;
                raw.processor = None;
                result.push(raw);
            }

            Ok(result)
        }

        fn collect_raw_threads(&mut self) -> anyhow::Result<Vec<RawProcessData>> {
            if !self.is_available {
                return Err(anyhow::anyhow!(
                    "Task iter backend not available: {}",
                    self.unavail_reason
                ));
            }

            let entries = self.collect_entries()?;
            Ok(entries
                .iter()
                .map(|e| {
                    let mut raw = Self::entry_to_raw(e);
                    raw.is_thread_view = true;
                    // Clear BPF-provided CPU time fields (utime/stime/gtime) so that
                    // supplement_stat reads from /proc/{tgid}/task/{tid}/stat instead.
                    //
                    // Why: BPF reads task->utime/stime which are raw tick-sampled values
                    // NOT adjusted by the kernel's cputime_adjust(). The kernel function
                    // cputime_adjust() ensures (utime + stime <= se.sum_exec_runtime),
                    // preventing per-thread CPU% from exceeding 100%. Without this
                    // adjustment, KVM vcpu threads (which spend nearly all time in guest
                    // mode) can show utime+stime > actual_runtime, causing CPU% > 100%.
                    //
                    // /proc/{tgid}/task/{tid}/stat returns cputime_adjust()'d values,
                    // so we let supplement_stat read those for accurate CPU accounting.
                    // We keep processor (recent_used_cpu) from BPF as it's accurate.
                    raw.cpu_utime_ticks = None;
                    raw.cpu_stime_ticks = None;
                    raw.guest_time_ticks = None;
                    raw
                })
                .collect())
        }

        fn cleanup(&mut self) {
            self.ebpf = None;
            self.is_available = false;
        }
    }

    // ========================================================================
    // Data conversion helpers
    // ========================================================================

    impl TaskIterBackend {
        /// CLK_TCK value, typically 100 on Linux.
        fn clk_tck() -> u64 {
            static CLK_TCK: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
            *CLK_TCK.get_or_init(|| {
                let val = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
                if val > 0 { val as u64 } else { 100 }
            })
        }

        /// Convert nanoseconds to clock ticks: ticks = ns * CLK_TCK / 1_000_000_000
        #[inline]
        fn ns_to_ticks(ns: u64) -> u64 {
            let clk_tck = Self::clk_tck();
            (ns as u128 * clk_tck as u128 / 1_000_000_000u128) as u64
        }

        /// Convert a TaskIterEntry into RawProcessData.
        fn entry_to_raw(entry: &TaskIterEntry) -> RawProcessData {
            let comm_end = entry
                .comm
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(entry.comm.len());
            let comm = String::from_utf8_lossy(&entry.comm[..comm_end]).to_string();

            RawProcessData {
                pid: entry.pid,
                tgid: Some(entry.tgid),
                uid: Some(entry.uid),
                nice: Some(entry.nice),
                comm: if !comm.is_empty() { Some(comm) } else { None },
                cpu_utime_ticks: Some(Self::ns_to_ticks(entry.utime)),
                cpu_stime_ticks: Some(Self::ns_to_ticks(entry.stime)),
                starttime: Some(Self::ns_to_ticks(entry.start_time)),
                // state is NOT read by the BPF program: the field was renamed
                // `state` -> `__state` in 5.14, which a single CO-RE field name
                // can't span. supplement_stat fills it from /proc/{pid}/stat.
                state: None,
                processor: Some(entry.processor),
                guest_time_ticks: Some(Self::ns_to_ticks(entry.gtime)),
                vsize_bytes: if entry.vsize_bytes > 0 {
                    Some(entry.vsize_bytes)
                } else {
                    None // kernel threads have no mm
                },
                rss_pages: if entry.rss_pages > 0 {
                    Some(entry.rss_pages)
                } else {
                    None // rss_stat hard to read in BPF; supplement_stat fills it
                },
                threads: if entry.num_threads > 0 {
                    Some(entry.num_threads)
                } else {
                    None
                },
                io_read_bytes: None,
                io_write_bytes: None,
                net_rx_bytes: None,
                net_tx_bytes: None,
                net_rx_packets: None,
                net_tx_packets: None,
                cpu_delay_total: None,
                blkio_delay_total: None,
                swapin_delay_total: None,
                freepages_delay_total: None,
                thrashing_delay_total: None,
                compact_delay_total: None,
                wpcopy_delay_total: None,
                irq_delay_total: None,
                nvcsw: None,
                nivcsw: None,
                is_thread_view: false, // set to true by collect_raw_threads caller
            }
        }
    }
}

// ============================================================================
// Stub when "ebpf" feature is disabled
// ============================================================================

#[cfg(not(feature = "ebpf"))]
mod inner {
    use super::*;

    pub struct TaskIterBackend;

    impl TaskIterBackend {
        pub fn new() -> Self {
            Self
        }

        pub fn unavail_reason(&self) -> &str {
            "compiled without ebpf feature"
        }
    }

    impl ProcessBackend for TaskIterBackend {
        fn name(&self) -> &str {
            "task_iter (disabled)"
        }

        fn available(&self) -> bool {
            false
        }

        fn collect_raw(&mut self) -> anyhow::Result<Vec<RawProcessData>> {
            Err(anyhow::anyhow!(
                "Task iter backend compiled out (feature disabled)"
            ))
        }
    }
}

pub use inner::TaskIterBackend;
