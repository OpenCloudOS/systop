// LongVmexitRule — detect VM exits exceeding a duration threshold
//
// Uses tracepoint/kvm/kvm_exit + tracepoint/kvm/kvm_entry to measure
// vmexit handling latency. When duration > threshold, emits a TriggerEvent
// including the kernel stack trace captured at kvm_entry time.
//
// The kernel stack trace reveals which KVM exit handler path was slow,
// making it invaluable for diagnosing virtualization performance issues
// (e.g. slow MMIO emulation, EPT violation storms, lock contention in
// kvm_mmu_page_fault, etc.).
//
// BPF loading and ring buffer consumption are handled by aya via bpf_loader.

use std::collections::HashMap;

use anyhow::Result;

use super::bpf_loader::inner::{LoadedTriggerProg, TracepointSpec};
use super::common::{
    CRITICAL_DURATION_MS, CommFilter, DEFAULT_THRESHOLD_US, EVENT_RING_NAME, MAX_STACK_DEPTH,
    aligned_bpf, cstr_from_bytes, format_stack_trace, impl_rule_state, load_kallsyms, load_prog,
};
use super::kallsyms::KallsymsResolver;
use super::{TriggerEvent, TriggerRule, TriggerRuleConfig, TriggerSeverity};

/// Pre-compiled BPF ELF for long_vmexit trigger program.
const BPF_OBJ: &[u8] = aligned_bpf!("../../../bpf/trigger_long_vmexit.bpf.o");

/// Event struct matching the BPF program's `struct trigger_long_vmexit_event`.
/// Must match the C struct layout exactly.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct TriggerLongVmexitEvent {
    timestamp_ns: u64,
    pid: u32,
    vcpu_id: u32,
    exit_reason: u32,
    cpu: u32,
    duration_ns: u64,
    guest_rip: u64,
    info1: u64,
    info2: u64,
    comm: [u8; 16],
    kstack: [u64; MAX_STACK_DEPTH],
    kstack_depth: u32,
    _pad: u32,
}

const EVENT_SIZE: usize = std::mem::size_of::<TriggerLongVmexitEvent>();

// ============================================================================
// VMX exit reason names (Intel VT-x)
// ============================================================================

fn vmx_exit_reason_name(reason: u32) -> &'static str {
    match reason {
        0 => "EXCEPTION_NMI",
        1 => "EXTERNAL_INTERRUPT",
        2 => "TRIPLE_FAULT",
        3 => "INIT_SIGNAL",
        7 => "INTERRUPT_WINDOW",
        8 => "NMI_WINDOW",
        9 => "TASK_SWITCH",
        10 => "CPUID",
        12 => "HLT",
        13 => "INVD",
        14 => "INVLPG",
        15 => "RDPMC",
        16 => "RDTSC",
        18 => "VMCALL",
        28 => "CR_ACCESS",
        29 => "DR_ACCESS",
        30 => "IO_INSTRUCTION",
        31 => "MSR_READ",
        32 => "MSR_WRITE",
        33 => "INVALID_STATE",
        36 => "MWAIT_INSTRUCTION",
        37 => "MONITOR_TRAP_FLAG",
        39 => "MONITOR_INSTRUCTION",
        40 => "PAUSE_INSTRUCTION",
        41 => "MCE_DURING_VMENTRY",
        43 => "TPR_BELOW_THRESHOLD",
        44 => "APIC_ACCESS",
        45 => "EOI_INDUCED",
        46 => "GDTR_IDTR",
        47 => "LDTR_TR",
        48 => "EPT_VIOLATION",
        49 => "EPT_MISCONFIG",
        50 => "INVEPT",
        51 => "RDTSCP",
        52 => "PREEMPTION_TIMER",
        53 => "INVVPID",
        54 => "WBINVD",
        55 => "XSETBV",
        56 => "APIC_WRITE",
        57 => "RDRAND",
        58 => "INVPCID",
        59 => "VMFUNC",
        60 => "ENCLS",
        61 => "RDSEED",
        62 => "PML_FULL",
        63 => "XSAVES",
        64 => "XRSTORS",
        67 => "UMWAIT",
        68 => "TPAUSE",
        _ => "UNKNOWN",
    }
}

// ============================================================================
// LongVmexitRule
// ============================================================================

pub struct LongVmexitRule {
    threshold_us: u64,
    comm_filter: CommFilter,
    bpf_prog: Option<LoadedTriggerProg>,
    is_available: bool,
    kallsyms: Option<KallsymsResolver>,
    /// Cache for resolved exit reasons (to avoid repeated formatting)
    exit_reason_cache: HashMap<u32, String>,
}

impl LongVmexitRule {
    pub fn new(config: &TriggerRuleConfig) -> Self {
        Self {
            threshold_us: config.threshold_us.unwrap_or(DEFAULT_THRESHOLD_US),
            comm_filter: CommFilter::from_config(config),
            bpf_prog: None,
            is_available: false,
            kallsyms: None,
            exit_reason_cache: HashMap::new(),
        }
    }

    fn parse_event(&mut self, data: &[u8]) -> Option<TriggerEvent> {
        if data.len() < EVENT_SIZE {
            log::debug!(
                "long_vmexit: event too small: {} < {}",
                data.len(),
                EVENT_SIZE
            );
            return None;
        }

        // SAFETY: `data.len() >= EVENT_SIZE` is checked above, and the event
        // type is `#[repr(C)]` + `Copy` with only integer/byte-array fields, so
        // every bit pattern is valid. `read_unaligned` handles the ring
        // buffer's unaligned byte offset.
        let event: TriggerLongVmexitEvent =
            unsafe { std::ptr::read_unaligned(data.as_ptr() as *const TriggerLongVmexitEvent) };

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

        // Get or cache exit reason name
        let exit_reason_str = self
            .exit_reason_cache
            .entry(event.exit_reason)
            .or_insert_with(|| {
                format!(
                    "{}({})",
                    vmx_exit_reason_name(event.exit_reason),
                    event.exit_reason
                )
            })
            .clone();

        // Build kernel stack trace string
        let stack_str =
            format_stack_trace(&event.kstack, event.kstack_depth, self.kallsyms.as_ref());

        let mut fields = vec![
            ("pid".to_string(), event.pid.to_string()),
            ("comm".to_string(), format!("\"{}\"", comm)),
            ("vcpu".to_string(), event.vcpu_id.to_string()),
            ("exit_reason".to_string(), exit_reason_str),
            ("duration".to_string(), format!("{:.2}ms", duration_ms)),
            ("cpu".to_string(), event.cpu.to_string()),
            ("guest_rip".to_string(), format!("0x{:x}", event.guest_rip)),
        ];

        // Only add info1/info2 if non-zero (they provide exit-reason-specific details)
        if event.info1 != 0 {
            fields.push(("info1".to_string(), format!("0x{:x}", event.info1)));
        }
        if event.info2 != 0 {
            fields.push(("info2".to_string(), format!("0x{:x}", event.info2)));
        }

        // Add kernel stack trace
        if !stack_str.is_empty() {
            fields.push(("kstack".to_string(), stack_str));
        }

        Some(TriggerEvent {
            timestamp_ns: event.timestamp_ns,
            rule_name: "long_vmexit".to_string(),
            severity,
            fields,
        })
    }
}

impl TriggerRule for LongVmexitRule {
    fn name(&self) -> &str {
        "long_vmexit"
    }

    fn init(&mut self) -> Result<()> {
        // Load kallsyms for stack symbol resolution
        if let Some(resolver) = load_kallsyms("long_vmexit") {
            self.kallsyms = Some(resolver);
        }

        // Load the BPF program with the shared threshold global and tracepoints.
        let prog = load_prog(
            self.threshold_us,
            BPF_OBJ,
            &[
                TracepointSpec {
                    prog_name: "handle_kvm_exit".to_string(),
                    category: "kvm".to_string(),
                    tp_name: "kvm_exit".to_string(),
                },
                TracepointSpec {
                    prog_name: "handle_kvm_entry".to_string(),
                    category: "kvm".to_string(),
                    tp_name: "kvm_entry".to_string(),
                },
            ],
        )?;

        log::info!(
            "long_vmexit rule initialized: threshold={}us",
            self.threshold_us
        );

        self.bpf_prog = Some(prog);
        self.is_available = true;
        Ok(())
    }

    impl_rule_state!();
}
