// SchedDelayRule — detect scheduling latency exceeding threshold
//
// Uses tracepoint/sched/sched_wakeup + tracepoint/sched/sched_switch
// to measure runqueue latency. When delay > threshold, emits a TriggerEvent.
//
// BPF loading and ring buffer consumption are handled by aya via bpf_loader.

use anyhow::Result;

use super::bpf_loader::inner::{LoadedTriggerProg, TracepointSpec};
use super::common::{
    CRITICAL_DURATION_MS, CommFilter, DEFAULT_THRESHOLD_US, EVENT_RING_NAME, aligned_bpf,
    cstr_from_bytes, impl_rule_state, load_prog,
};
use super::{TriggerEvent, TriggerRule, TriggerRuleConfig, TriggerSeverity};

/// Pre-compiled BPF ELF for sched_delay trigger program.
const BPF_OBJ: &[u8] = aligned_bpf!("../../../bpf/sched_delay.bpf.o");

/// Event struct matching the BPF program's `struct trigger_sched_event`.
/// Must match the C struct layout exactly.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct TriggerSchedDelayEvent {
    timestamp_ns: u64,
    pid: u32,
    tid: u32,
    delay_ns: u64,
    cpu: u32,
    prev_pid: u32,
    comm: [u8; 16],
    prev_comm: [u8; 16],
}

const EVENT_SIZE: usize = std::mem::size_of::<TriggerSchedDelayEvent>();

pub struct SchedDelayRule {
    threshold_us: u64,
    comm_filter: CommFilter,
    bpf_prog: Option<LoadedTriggerProg>,
    is_available: bool,
}

impl SchedDelayRule {
    pub fn new(config: &TriggerRuleConfig) -> Self {
        Self {
            threshold_us: config.threshold_us.unwrap_or(DEFAULT_THRESHOLD_US),
            comm_filter: CommFilter::from_config(config),
            bpf_prog: None,
            is_available: false,
        }
    }

    fn parse_event(&self, data: &[u8]) -> Option<TriggerEvent> {
        if data.len() < EVENT_SIZE {
            return None;
        }

        // SAFETY: `data.len() >= EVENT_SIZE` is checked above, and the event
        // type is `#[repr(C)]` + `Copy` with only integer/byte-array fields, so
        // every bit pattern is valid. `read_unaligned` handles the ring
        // buffer's unaligned byte offset.
        let event: TriggerSchedDelayEvent =
            unsafe { std::ptr::read_unaligned(data.as_ptr() as *const TriggerSchedDelayEvent) };

        let comm = cstr_from_bytes(&event.comm);
        let prev_comm = cstr_from_bytes(&event.prev_comm);

        if !self.comm_filter.accept(&comm) {
            return None;
        }

        let delay_ms = event.delay_ns as f64 / 1_000_000.0;
        let severity = if delay_ms >= CRITICAL_DURATION_MS {
            TriggerSeverity::Critical
        } else {
            TriggerSeverity::Warning
        };

        Some(TriggerEvent {
            timestamp_ns: event.timestamp_ns,
            rule_name: "sched_delay".to_string(),
            severity,
            fields: vec![
                ("pid".to_string(), event.pid.to_string()),
                ("comm".to_string(), format!("\"{}\"", comm)),
                ("delay".to_string(), format!("{:.1}ms", delay_ms)),
                ("cpu".to_string(), event.cpu.to_string()),
                (
                    "prev".to_string(),
                    format!("\"{}\"(pid={})", prev_comm, event.prev_pid),
                ),
            ],
        })
    }
}

impl TriggerRule for SchedDelayRule {
    fn name(&self) -> &str {
        "sched_delay"
    }

    fn init(&mut self) -> Result<()> {
        // Load the BPF program with the shared threshold global and tracepoints.
        let prog = load_prog(
            self.threshold_us,
            BPF_OBJ,
            &[
                TracepointSpec {
                    prog_name: "handle_wakeup".to_string(),
                    category: "sched".to_string(),
                    tp_name: "sched_wakeup".to_string(),
                },
                TracepointSpec {
                    prog_name: "handle_switch".to_string(),
                    category: "sched".to_string(),
                    tp_name: "sched_switch".to_string(),
                },
            ],
        )?;

        log::info!(
            "sched_delay rule initialized: threshold={}us",
            self.threshold_us
        );

        self.bpf_prog = Some(prog);
        self.is_available = true;
        Ok(())
    }

    impl_rule_state!();
}
