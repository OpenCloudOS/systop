// Optional BPF-backed KVM exit accounting (tracepoint/kvm/kvm_exit).
//
// Why: on aarch64 the per-VM debugfs directory only exposes a handful of
// counters (`exits`, `wfi_exit_stat`, `wfe_exit_stat`, `hvc_exit_stat`,
// `mmio_exit_user`, `mmio_exit_kernel`). IRQ delivery, SYS64 system-register
// traps, FP/ASIMD traps and friends have **no** counter file, so `exits`
// grows while every reason counter stays flat. Counting in BPF from the
// tracepoint gives the full breakdown; the cost is one atomic hash increment
// per exit (no ring buffer, no per-event copy to user space).
//
// Portability: the tracepoint argument layout is architecture specific, so
// `bpf/kvm_exit_stat.bpf.c` is compiled once per arch (`make bpf-kvm-exit`)
// and the matching object is selected here at compile time.
//
// Availability: loading requires root/CAP_BPF. The collector treats a failed
// load as "feature off" and keeps using the debugfs counters.

use std::collections::HashMap as StdHashMap;

use anyhow::{Context, Result};
use aya::maps::HashMap as BpfHashMap;
use aya::maps::MapData;
use aya::programs::TracePoint;
use aya::{Ebpf, EbpfLoader};

use super::collector::ExitReasonStat;

/// Embed a pre-compiled BPF object with the 8-byte alignment aya requires.
macro_rules! aligned_obj {
    ($path:literal) => {{
        #[repr(C, align(8))]
        struct __AlignedObj {
            data: [u8; include_bytes!($path).len()],
        }
        static __OBJ: __AlignedObj = __AlignedObj {
            data: *include_bytes!($path),
        };
        &__OBJ.data as &'static [u8]
    }};
}

#[cfg(target_arch = "aarch64")]
const BPF_OBJ: &[u8] = aligned_obj!("../../../bpf/kvm_exit_stat_aarch64.bpf.o");
#[cfg(target_arch = "x86_64")]
const BPF_OBJ: &[u8] = aligned_obj!("../../../bpf/kvm_exit_stat_x86_64.bpf.o");
#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
const BPF_OBJ: &[u8] = &[];

/// Reason codes reserved for non-TRAP exception classes (aarch64).
#[cfg(target_arch = "aarch64")]
const REASON_IRQ: u32 = 0x100;
#[cfg(target_arch = "aarch64")]
const REASON_SERROR: u32 = 0x101;
#[cfg(target_arch = "aarch64")]
const REASON_HYP_GONE: u32 = 0x102;
#[cfg(target_arch = "aarch64")]
const REASON_OTHER: u32 = 0x1ff;

/// Loads and owns the `kvm_exit_stat` BPF program.
pub struct KvmExitTracer {
    /// Keeps program + map fds alive; the link is detached on drop.
    _ebpf: Ebpf,
    /// `key = (tgid << 32) | reason` → cumulative exit count.
    counts: BpfHashMap<MapData, u64, u64>,
    /// Last observed cumulative values, for delta computation.
    prev: StdHashMap<(u32, u32), u64>,
    /// False until the first sample has seeded `prev` (avoids reporting the
    /// whole counter history as one huge delta on the first tick).
    primed: bool,
}

impl KvmExitTracer {
    /// Load the BPF object and attach `tracepoint/kvm/kvm_exit`.
    ///
    /// Returns `Err` when BPF is unusable (no permission, missing tracepoint,
    /// unsupported arch); callers are expected to fall back gracefully.
    pub fn load() -> Result<Self> {
        // Bump RLIMIT_MEMLOCK (needed on kernels < 5.11 without memcg accounting)
        let rlim = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };

        let mut ebpf = EbpfLoader::new()
            .load(BPF_OBJ)
            .context("failed to load kvm_exit_stat BPF object")?;

        let prog: &mut TracePoint = ebpf
            .program_mut("handle_kvm_exit")
            .context("BPF program 'handle_kvm_exit' not found in ELF")?
            .try_into()
            .context("'handle_kvm_exit' is not a tracepoint program")?;
        prog.load().context("failed to load BPF program")?;
        prog.attach("kvm", "kvm_exit")
            .context("failed to attach to tracepoint kvm/kvm_exit")?;

        let counts = BpfHashMap::try_from(
            ebpf.take_map("exit_count")
                .context("map 'exit_count' not found in ELF")?,
        )
        .context("'exit_count' is not a hash map")?;

        Ok(Self {
            _ebpf: ebpf,
            counts,
            prev: StdHashMap::new(),
            primed: false,
        })
    }

    /// Sample the counters and return, per VM pid, the exit reasons with a
    /// non-zero delta over the last interval, sorted by delta descending.
    ///
    /// `interval` is the seconds elapsed since the previous sample; it is only
    /// used to derive the per-second rate.
    pub fn sample(&mut self, interval: f64) -> StdHashMap<u32, Vec<ExitReasonStat>> {
        let mut out: StdHashMap<u32, Vec<ExitReasonStat>> = StdHashMap::new();
        let mut current: StdHashMap<(u32, u32), u64> = StdHashMap::new();

        for item in self.counts.iter() {
            let Ok((key, total)) = item else {
                continue;
            };
            let pid = (key >> 32) as u32;
            let reason = (key & 0xffff_ffff) as u32;
            current.insert((pid, reason), total);

            if !self.primed {
                continue;
            }

            let prev = self.prev.get(&(pid, reason)).copied().unwrap_or(0);
            let delta = total.saturating_sub(prev);
            if delta == 0 {
                continue;
            }

            let rate = if interval > 0.0 {
                delta as f64 / interval
            } else {
                0.0
            };
            out.entry(pid).or_default().push(ExitReasonStat {
                name: reason_name(reason),
                delta,
                rate,
            });
        }

        self.prev = current;
        self.primed = true;

        for stats in out.values_mut() {
            stats.sort_by(|a, b| b.delta.cmp(&a.delta).then_with(|| a.name.cmp(&b.name)));
        }
        out
    }
}

/// Human-readable name for an encoded exit reason (see the BPF program).
fn reason_name(reason: u32) -> String {
    #[cfg(target_arch = "aarch64")]
    {
        arm64_reason_name(reason)
    }
    #[cfg(target_arch = "x86_64")]
    {
        x86_reason_name(reason)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        format!("EXIT_{reason}")
    }
}

/// aarch64: `reason < 0x100` is an `ESR_ELx_EC`, otherwise an exception class.
#[cfg(target_arch = "aarch64")]
fn arm64_reason_name(reason: u32) -> String {
    if reason >= 0x100 {
        return match reason {
            REASON_IRQ => "IRQ".to_string(),
            REASON_SERROR => "SERROR".to_string(),
            REASON_HYP_GONE => "HYP_GONE".to_string(),
            REASON_OTHER => "OTHER".to_string(),
            other => format!("CLASS_{other:#x}"),
        };
    }

    let name = match reason {
        0x00 => "UNKNOWN",
        0x01 => "WFx",
        0x03 => "CP15_32",
        0x04 => "CP15_64",
        0x05 => "CP14_MR",
        0x06 => "CP14_LS",
        0x07 => "FP_ASIMD",
        0x08 => "CP10_ID",
        0x09 => "PAC",
        0x0c => "CP14_64",
        0x15 => "SVC64",
        0x16 => "HVC64",
        0x17 => "SMC64",
        0x18 => "SYS64",
        0x19 => "SVE",
        0x1f => "IMP_DEF",
        0x20 => "IABT_LOW",
        0x21 => "IABT_CUR",
        0x22 => "PC_ALIGN",
        0x24 => "DABT_LOW",
        0x25 => "DABT_CUR",
        0x26 => "SP_ALIGN",
        0x28 => "FP_EXC32",
        0x2c => "FP_EXC64",
        0x2f => "SERROR_EC",
        0x30 => "BREAKPT_LOW",
        0x31 => "BREAKPT_CUR",
        0x32 => "SOFTSTP_LOW",
        0x33 => "SOFTSTP_CUR",
        0x34 => "WATCHPT_LOW",
        0x35 => "WATCHPT_CUR",
        0x38 => "BKPT32",
        0x3a => "VECTOR32",
        0x3c => "BRK64",
        other => return format!("EC_{other:#x}"),
    };
    name.to_string()
}

/// x86: the tracepoint carries the raw VMX/SVM exit reason.
#[cfg(target_arch = "x86_64")]
fn x86_reason_name(reason: u32) -> String {
    let name = match reason {
        0 => "EXCEPTION_NMI",
        1 => "EXT_IRQ",
        2 => "TRIPLE_FAULT",
        7 => "INT_WINDOW",
        8 => "NMI_WINDOW",
        10 => "CPUID",
        12 => "HLT",
        16 => "RDTSC",
        18 => "VMCALL",
        28 => "CR_ACCESS",
        29 => "DR_ACCESS",
        30 => "IO",
        31 => "RDMSR",
        32 => "WRMSR",
        36 => "MWAIT",
        40 => "PAUSE",
        44 => "APIC_ACCESS",
        48 => "EPT_VIOLATION",
        49 => "EPT_MISCONFIG",
        51 => "RDTSCP",
        54 => "WBINVD",
        55 => "XSETBV",
        56 => "APIC_WRITE",
        58 => "INVPCID",
        other => return format!("EXIT_{other}"),
    };
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_arch = "aarch64")]
    fn arm64_reason_names_cover_trap_and_class() {
        assert_eq!(arm64_reason_name(0x01), "WFx");
        assert_eq!(arm64_reason_name(0x18), "SYS64");
        assert_eq!(arm64_reason_name(0x24), "DABT_LOW");
        assert_eq!(arm64_reason_name(REASON_IRQ), "IRQ");
        assert_eq!(arm64_reason_name(REASON_SERROR), "SERROR");
        assert_eq!(arm64_reason_name(REASON_HYP_GONE), "HYP_GONE");
        assert_eq!(arm64_reason_name(0x2a), "EC_0x2a");
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn x86_reason_names_map_common_exits() {
        assert_eq!(x86_reason_name(30), "IO");
        assert_eq!(x86_reason_name(48), "EPT_VIOLATION");
        assert_eq!(x86_reason_name(999), "EXIT_999");
    }

    #[test]
    fn key_encoding_round_trips() {
        // Mirrors the BPF-side encoding: pid in the high 32 bits.
        let pid: u32 = 138916;
        let reason: u32 = 0x18;
        let key: u64 = ((pid as u64) << 32) | reason as u64;
        assert_eq!((key >> 32) as u32, pid);
        assert_eq!((key & 0xffff_ffff) as u32, reason);
    }
}
