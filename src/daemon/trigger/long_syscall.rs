// LongSyscallRule — detect system calls that take longer than a threshold
//
// Uses tracepoint/raw_syscalls/sys_enter + sys_exit. Only the syscalls named
// in the filter (configurable via `syscall_ids`) are timed, because
// sys_enter/sys_exit fire on every single call on the host: tracking all of
// them is measurably expensive.
//
// The kernel stack is taken at sys_exit, while the call is still running, so
// it points at the kernel path that consumed the time.

use anyhow::Result;

use super::bpf_loader::inner::{LoadedTriggerProg, TracepointSpec};
use super::common::{
    CRITICAL_DURATION_MS, CommFilter, DEFAULT_THRESHOLD_US, EVENT_RING_NAME, MAX_STACK_DEPTH,
    aligned_bpf, cstr_from_bytes, format_stack_trace, impl_rule_state, load_kallsyms, load_prog,
};
use super::kallsyms::KallsymsResolver;
use super::{TriggerEvent, TriggerRule, TriggerRuleConfig, TriggerSeverity};

/// Highest syscall id the BPF-side filter table covers (must match C side)
const MAX_SYSCALLS: u32 = 512;

/// Pre-compiled BPF ELF for long_syscall trigger program.
const BPF_OBJ: &[u8] = aligned_bpf!("../../../bpf/trigger_long_syscall.bpf.o");

/// Event struct matching the BPF program's `struct trigger_long_syscall_event`.
/// Must match the C struct layout exactly.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct TriggerLongSyscallEvent {
    timestamp_ns: u64,
    pid: u32,
    tid: u32,
    syscall_id: u32,
    cpu: u32,
    duration_ns: u64,
    ret: i64,
    comm: [u8; 16],
    kstack: [u64; MAX_STACK_DEPTH],
    kstack_depth: u32,
    _pad: u32,
}

const EVENT_SIZE: usize = std::mem::size_of::<TriggerLongSyscallEvent>();

// ============================================================================
// Syscall numbering is architecture-specific, so each ABI gets its own table.
//
// Only calls that plausibly show up in this trigger are listed; anything else
// is reported as `sys_<id>`, and `syscall_ids` accepts raw numbers too, so a
// call missing from the table can still be tracked by id.
// ============================================================================

#[cfg(target_arch = "x86_64")]
mod abi {
    pub const NAMES: &[(u32, &str)] = &[
        (0, "read"),
        (1, "write"),
        (2, "open"),
        (3, "close"),
        (4, "stat"),
        (5, "fstat"),
        (6, "lstat"),
        (7, "poll"),
        (8, "lseek"),
        (9, "mmap"),
        (10, "mprotect"),
        (11, "munmap"),
        (12, "brk"),
        (16, "ioctl"),
        (17, "pread64"),
        (18, "pwrite64"),
        (19, "readv"),
        (20, "writev"),
        (21, "access"),
        (22, "pipe"),
        (23, "select"),
        (24, "sched_yield"),
        (25, "mremap"),
        (26, "msync"),
        (32, "dup"),
        (33, "dup2"),
        (35, "nanosleep"),
        (39, "getpid"),
        (41, "socket"),
        (42, "connect"),
        (43, "accept"),
        (44, "sendto"),
        (45, "recvfrom"),
        (46, "sendmsg"),
        (47, "recvmsg"),
        (48, "shutdown"),
        (49, "bind"),
        (50, "listen"),
        (56, "clone"),
        (57, "fork"),
        (58, "vfork"),
        (59, "execve"),
        (60, "exit"),
        (61, "wait4"),
        (62, "kill"),
        (72, "fcntl"),
        (73, "flock"),
        (74, "fsync"),
        (75, "fdatasync"),
        (76, "truncate"),
        (77, "ftruncate"),
        (78, "getdents"),
        (80, "chdir"),
        (82, "rename"),
        (83, "mkdir"),
        (84, "rmdir"),
        (87, "unlink"),
        (88, "symlink"),
        (89, "readlink"),
        (90, "chmod"),
        (91, "fchmod"),
        (92, "chown"),
        (93, "fchown"),
        (96, "gettimeofday"),
        (97, "getrlimit"),
        (98, "getrusage"),
        (99, "sysinfo"),
        (102, "getuid"),
        (104, "getgid"),
        (105, "setuid"),
        (106, "setgid"),
        (110, "getppid"),
        (158, "arch_prctl"),
        (162, "sync"),
        (186, "gettid"),
        (202, "futex"),
        (203, "sched_setaffinity"),
        (204, "sched_getaffinity"),
        (206, "io_setup"),
        (207, "io_destroy"),
        (208, "io_getevents"),
        (209, "io_submit"),
        (210, "io_cancel"),
        (217, "getdents64"),
        (228, "clock_gettime"),
        (230, "clock_nanosleep"),
        (231, "exit_group"),
        (232, "epoll_wait"),
        (233, "epoll_ctl"),
        (234, "tgkill"),
        (257, "openat"),
        (263, "unlinkat"),
        (264, "renameat"),
        (270, "pselect6"),
        (271, "ppoll"),
        (275, "splice"),
        (281, "epoll_pwait"),
        (285, "fallocate"),
        (332, "statx"),
    ];

    /// Tracked by default: calls that can block on I/O, locks or timers.
    pub const DEFAULT: &[&str] = &[
        "read",
        "write",
        "pread64",
        "pwrite64",
        "readv",
        "writev",
        "fsync",
        "fdatasync",
        "sync",
        "msync",
        "futex",
        "poll",
        "ppoll",
        "select",
        "pselect6",
        "epoll_wait",
        "epoll_pwait",
        "io_submit",
        "io_getevents",
        "nanosleep",
        "clock_nanosleep",
        "openat",
        "unlinkat",
        "renameat",
        "sendmsg",
        "recvmsg",
        "flock",
    ];
}

// aarch64 uses the asm-generic numbering: no legacy entry points (no plain
// `open` / `poll` / `select` / `fork`), only the `*at` and `*64` variants.
#[cfg(target_arch = "aarch64")]
mod abi {
    pub const NAMES: &[(u32, &str)] = &[
        (0, "io_setup"),
        (1, "io_destroy"),
        (2, "io_submit"),
        (3, "io_cancel"),
        (4, "io_getevents"),
        (21, "epoll_ctl"),
        (22, "epoll_pwait"),
        (23, "dup"),
        (25, "fcntl"),
        (29, "ioctl"),
        (32, "flock"),
        (34, "mkdirat"),
        (35, "unlinkat"),
        (38, "renameat"),
        (45, "truncate"),
        (46, "ftruncate"),
        (47, "fallocate"),
        (48, "faccessat"),
        (49, "chdir"),
        (52, "fchmod"),
        (55, "fchown"),
        (56, "openat"),
        (57, "close"),
        (61, "getdents64"),
        (62, "lseek"),
        (63, "read"),
        (64, "write"),
        (65, "readv"),
        (66, "writev"),
        (67, "pread64"),
        (68, "pwrite64"),
        (71, "sendfile"),
        (72, "pselect6"),
        (73, "ppoll"),
        (76, "splice"),
        (78, "readlinkat"),
        (79, "newfstatat"),
        (80, "fstat"),
        (81, "sync"),
        (82, "fsync"),
        (83, "fdatasync"),
        (93, "exit"),
        (94, "exit_group"),
        (98, "futex"),
        (101, "nanosleep"),
        (113, "clock_gettime"),
        (115, "clock_nanosleep"),
        (122, "sched_setaffinity"),
        (123, "sched_getaffinity"),
        (124, "sched_yield"),
        (129, "kill"),
        (131, "tgkill"),
        (144, "setgid"),
        (146, "setuid"),
        (163, "getrlimit"),
        (165, "getrusage"),
        (169, "gettimeofday"),
        (172, "getpid"),
        (173, "getppid"),
        (174, "getuid"),
        (176, "getgid"),
        (178, "gettid"),
        (179, "sysinfo"),
        (198, "socket"),
        (200, "bind"),
        (201, "listen"),
        (202, "accept"),
        (203, "connect"),
        (206, "sendto"),
        (207, "recvfrom"),
        (210, "shutdown"),
        (211, "sendmsg"),
        (212, "recvmsg"),
        (214, "brk"),
        (215, "munmap"),
        (216, "mremap"),
        (220, "clone"),
        (221, "execve"),
        (222, "mmap"),
        (226, "mprotect"),
        (227, "msync"),
        (242, "accept4"),
        (260, "wait4"),
        (291, "statx"),
    ];

    /// Tracked by default: calls that can block on I/O, locks or timers.
    pub const DEFAULT: &[&str] = &[
        "read",
        "write",
        "pread64",
        "pwrite64",
        "readv",
        "writev",
        "fsync",
        "fdatasync",
        "sync",
        "msync",
        "futex",
        "ppoll",
        "pselect6",
        "epoll_pwait",
        "io_submit",
        "io_getevents",
        "nanosleep",
        "clock_nanosleep",
        "openat",
        "unlinkat",
        "renameat",
        "sendmsg",
        "recvmsg",
        "flock",
        "sendfile",
    ];
}

/// Unknown architecture: names cannot be resolved, so `syscall_ids` has to be
/// configured with raw numbers.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
mod abi {
    pub const NAMES: &[(u32, &str)] = &[];
    pub const DEFAULT: &[&str] = &[];
}

/// Compile-time guard: a name in `DEFAULT` that is missing from `NAMES` would
/// silently drop that call from the filter. This catches it for every
/// architecture, including ones we cannot run tests on.
const _: () = {
    const fn eq(a: &str, b: &str) -> bool {
        let (x, y) = (a.as_bytes(), b.as_bytes());
        if x.len() != y.len() {
            return false;
        }
        let mut i = 0;
        while i < x.len() {
            if x[i] != y[i] {
                return false;
            }
            i += 1;
        }
        true
    }

    let mut i = 0;
    while i < abi::DEFAULT.len() {
        let name = abi::DEFAULT[i];
        let mut found = false;
        let mut j = 0;
        while j < abi::NAMES.len() {
            if eq(abi::NAMES[j].1, name) {
                found = true;
                break;
            }
            j += 1;
        }
        assert!(found, "default syscall name is missing from the table");
        i += 1;
    }
};

fn syscall_name(id: u32) -> String {
    abi::NAMES
        .iter()
        .find(|(nid, _)| *nid == id)
        .map(|(_, name)| (*name).to_string())
        .unwrap_or_else(|| format!("sys_{}", id))
}

fn syscall_id(name: &str) -> Option<u32> {
    abi::NAMES
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(id, _)| *id)
}

// ============================================================================
// LongSyscallRule
// ============================================================================

pub struct LongSyscallRule {
    threshold_us: u64,
    comm_filter: CommFilter,
    /// Raw `syscall_ids` from the config; `None` means the default set.
    syscall_ids: Option<Vec<String>>,
    bpf_prog: Option<LoadedTriggerProg>,
    is_available: bool,
    kallsyms: Option<KallsymsResolver>,
}

impl LongSyscallRule {
    pub fn new(config: &TriggerRuleConfig) -> Self {
        Self {
            threshold_us: config.threshold_us.unwrap_or(DEFAULT_THRESHOLD_US),
            comm_filter: CommFilter::from_config(config),
            syscall_ids: config.syscall_ids.clone(),
            bpf_prog: None,
            is_available: false,
            kallsyms: None,
        }
    }

    /// Resolve the configured names/numbers into syscall ids, falling back to
    /// the default set when nothing usable was configured.
    fn tracked_ids(&self) -> Vec<u32> {
        let mut ids = Vec::new();

        if let Some(configured) = &self.syscall_ids {
            for entry in configured {
                match entry.trim().parse::<u32>() {
                    Ok(id) => ids.push(id),
                    Err(_) => match syscall_id(entry.trim()) {
                        Some(id) => ids.push(id),
                        None => log::warn!("long_syscall: unknown syscall '{}', skipped", entry),
                    },
                }
            }
            if ids.is_empty() {
                log::warn!("long_syscall: no usable syscall_ids, falling back to defaults");
            }
        }

        if ids.is_empty() {
            ids = abi::DEFAULT.iter().filter_map(|n| syscall_id(n)).collect();
        }

        ids.retain(|&id| id < MAX_SYSCALLS);
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn parse_event(&mut self, data: &[u8]) -> Option<TriggerEvent> {
        if data.len() < EVENT_SIZE {
            log::debug!(
                "long_syscall: event too small: {} < {}",
                data.len(),
                EVENT_SIZE
            );
            return None;
        }

        // SAFETY: `data.len() >= EVENT_SIZE` is checked above, and the event
        // type is `#[repr(C)]` + `Copy` with only integer/byte-array fields, so
        // every bit pattern is valid. `read_unaligned` handles the ring
        // buffer's unaligned byte offset.
        let event: TriggerLongSyscallEvent =
            unsafe { std::ptr::read_unaligned(data.as_ptr() as *const TriggerLongSyscallEvent) };

        let comm = cstr_from_bytes(&event.comm);

        if !self.comm_filter.accept(&comm) {
            return None;
        }

        let duration_ms = event.duration_ns as f64 / 1_000_000.0;
        let severity = if duration_ms >= CRITICAL_DURATION_MS {
            TriggerSeverity::Critical
        } else {
            TriggerSeverity::Warning
        };

        let mut fields = vec![
            ("pid".to_string(), event.pid.to_string()),
            ("tid".to_string(), event.tid.to_string()),
            ("comm".to_string(), format!("\"{}\"", comm)),
            (
                "syscall".to_string(),
                format!("{}({})", syscall_name(event.syscall_id), event.syscall_id),
            ),
            ("ret".to_string(), event.ret.to_string()),
            ("duration".to_string(), format!("{:.2}ms", duration_ms)),
            ("cpu".to_string(), event.cpu.to_string()),
        ];

        let stack_str =
            format_stack_trace(&event.kstack, event.kstack_depth, self.kallsyms.as_ref());
        if !stack_str.is_empty() {
            fields.push(("kstack".to_string(), stack_str));
        }

        Some(TriggerEvent {
            timestamp_ns: event.timestamp_ns,
            rule_name: "long_syscall".to_string(),
            severity,
            fields,
        })
    }
}

impl TriggerRule for LongSyscallRule {
    fn name(&self) -> &str {
        "long_syscall"
    }

    fn init(&mut self) -> Result<()> {
        if let Some(resolver) = load_kallsyms("long_syscall") {
            self.kallsyms = Some(resolver);
        }

        let tracked: Vec<(u32, u8)> = self.tracked_ids().iter().map(|&id| (id, 1u8)).collect();
        if tracked.is_empty() {
            // Only reachable on an architecture with no name table and no
            // numeric `syscall_ids`: attaching would time nothing at all.
            anyhow::bail!(
                "long_syscall: no syscalls to track on {} — set syscall_ids with raw numbers",
                std::env::consts::ARCH
            );
        }

        let mut prog = load_prog(
            self.threshold_us,
            BPF_OBJ,
            &[
                TracepointSpec {
                    prog_name: "handle_sys_enter".to_string(),
                    category: "raw_syscalls".to_string(),
                    tp_name: "sys_enter".to_string(),
                },
                TracepointSpec {
                    prog_name: "handle_sys_exit".to_string(),
                    category: "raw_syscalls".to_string(),
                    tp_name: "sys_exit".to_string(),
                },
            ],
        )?;

        // Publish the filter table; until this lands the table is all zeroes,
        // so nothing is timed yet — attaching first is safe.
        prog.fill_array_u8("syscall_filter", &tracked)?;

        log::info!(
            "long_syscall rule initialized: arch={}, threshold={}us, tracking {} syscalls",
            std::env::consts::ARCH,
            self.threshold_us,
            tracked.len()
        );

        self.bpf_prog = Some(prog);
        self.is_available = true;
        Ok(())
    }

    impl_rule_state!();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(syscall_ids: Option<Vec<String>>) -> TriggerRuleConfig {
        TriggerRuleConfig {
            name: "long_syscall".to_string(),
            enabled: true,
            threshold_us: Some(DEFAULT_THRESHOLD_US),
            filter_comm: None,
            exclude_comm: None,
            rate_limit: None,
            script: None,
            syscall_ids,
        }
    }

    /// The Rust struct is read straight out of the ring buffer, so a layout
    /// change that the C side does not share would silently corrupt events.
    #[test]
    fn event_layout_matches_the_bpf_struct() {
        assert_eq!(EVENT_SIZE, 192);
    }

    #[test]
    fn default_set_tracks_the_blocking_calls() {
        let rule = LongSyscallRule::new(&config(None));
        let ids = rule.tracked_ids();
        assert!(!ids.is_empty());
        assert!(ids.iter().all(|&id| id < MAX_SYSCALLS));
        for name in ["read", "fsync", "futex", "io_submit"] {
            assert!(ids.contains(&syscall_id(name).unwrap()), "missing {name}");
        }
    }

    #[test]
    fn configured_ids_accept_names_and_numbers() {
        let rule =
            LongSyscallRule::new(&config(Some(vec!["fsync".to_string(), "333".to_string()])));
        let ids = rule.tracked_ids();
        assert!(ids.contains(&syscall_id("fsync").unwrap()));
        assert!(ids.contains(&333));
        // Nothing outside the configured set.
        assert!(!ids.contains(&syscall_id("read").unwrap()));
    }

    /// A typo must not silently disable the rule.
    #[test]
    fn unusable_ids_fall_back_to_the_defaults() {
        let rule = LongSyscallRule::new(&config(Some(vec!["not_a_syscall".to_string()])));
        assert_eq!(
            rule.tracked_ids(),
            LongSyscallRule::new(&config(None)).tracked_ids()
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn x86_64_numbering() {
        assert_eq!(syscall_id("read"), Some(0));
        assert_eq!(syscall_id("openat"), Some(257));
        assert_eq!(syscall_id("epoll_wait"), Some(232));
    }

    /// aarch64 uses asm-generic numbers — the whole point of the split tables.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn aarch64_numbering() {
        assert_eq!(syscall_id("read"), Some(63));
        assert_eq!(syscall_id("openat"), Some(56));
        assert_eq!(syscall_id("io_submit"), Some(2));
    }

    #[test]
    fn unknown_ids_are_reported_by_number() {
        assert_eq!(syscall_name(syscall_id("read").unwrap()), "read");
        assert_eq!(syscall_name(9999), "sys_9999");
    }
}
