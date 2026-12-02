// LongDstateRule — detect processes that spent too long in D state
//
// Uses tracepoint/sched/sched_switch + tracepoint/sched/sched_wakeup to
// measure how long a task sat in TASK_UNINTERRUPTIBLE. When the duration
// exceeds the threshold, a TriggerEvent is emitted with the kernel stack
// captured at the moment the task blocked — that stack is what shows *why*
// it was stuck (io_schedule, __wait_on_buffer, jbd2 journal wait, ...).
//
// The duration is only known once the sleep ends, so a process that never
// wakes produces no event. This is deliberate: see doc/zh/daemon/trigger.md.

use anyhow::Result;

use super::bpf_loader::inner::{LoadedTriggerProg, TracepointSpec};
use super::common::{
    CRITICAL_DURATION_MS, CommFilter, DEFAULT_THRESHOLD_US, EVENT_RING_NAME, MAX_STACK_DEPTH,
    aligned_bpf, cstr_from_bytes, format_stack_trace, impl_rule_state, load_kallsyms, load_prog,
};
use super::kallsyms::KallsymsResolver;
use super::{TriggerEvent, TriggerRule, TriggerRuleConfig, TriggerSeverity};

/// Pre-compiled BPF ELF for long_dstate trigger program.
const BPF_OBJ: &[u8] = aligned_bpf!("../../../bpf/trigger_long_dstate.bpf.o");

/// Event struct matching the BPF program's `struct trigger_long_dstate_event`.
/// Must match the C struct layout exactly.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct TriggerLongDstateEvent {
    timestamp_ns: u64,
    pid: u32,
    tid: u32,
    duration_ns: u64,
    cpu: u32,
    _pad: u32,
    comm: [u8; 16],
    kstack: [u64; MAX_STACK_DEPTH],
    kstack_depth: u32,
    _pad2: u32,
}

const EVENT_SIZE: usize = std::mem::size_of::<TriggerLongDstateEvent>();

pub struct LongDstateRule {
    threshold_us: u64,
    comm_filter: CommFilter,
    bpf_prog: Option<LoadedTriggerProg>,
    is_available: bool,
    kallsyms: Option<KallsymsResolver>,
}

impl LongDstateRule {
    pub fn new(config: &TriggerRuleConfig) -> Self {
        Self {
            threshold_us: config.threshold_us.unwrap_or(DEFAULT_THRESHOLD_US),
            comm_filter: CommFilter::from_config(config),
            bpf_prog: None,
            is_available: false,
            kallsyms: None,
        }
    }

    fn parse_event(&mut self, data: &[u8]) -> Option<TriggerEvent> {
        if data.len() < EVENT_SIZE {
            log::debug!(
                "long_dstate: event too small: {} < {}",
                data.len(),
                EVENT_SIZE
            );
            return None;
        }

        // SAFETY: `data.len() >= EVENT_SIZE` is checked above, and the event
        // type is `#[repr(C)]` + `Copy` with only integer/byte-array fields, so
        // every bit pattern is valid. `read_unaligned` handles the ring
        // buffer's unaligned byte offset.
        let event: TriggerLongDstateEvent =
            unsafe { std::ptr::read_unaligned(data.as_ptr() as *const TriggerLongDstateEvent) };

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
            rule_name: "long_dstate".to_string(),
            severity,
            fields,
        })
    }
}

impl TriggerRule for LongDstateRule {
    fn name(&self) -> &str {
        "long_dstate"
    }

    fn init(&mut self) -> Result<()> {
        if let Some(resolver) = load_kallsyms("long_dstate") {
            self.kallsyms = Some(resolver);
        }

        let prog = load_prog(
            self.threshold_us,
            BPF_OBJ,
            &[
                TracepointSpec {
                    prog_name: "handle_switch".to_string(),
                    category: "sched".to_string(),
                    tp_name: "sched_switch".to_string(),
                },
                TracepointSpec {
                    prog_name: "handle_wakeup".to_string(),
                    category: "sched".to_string(),
                    tp_name: "sched_wakeup".to_string(),
                },
            ],
        )?;

        log::info!(
            "long_dstate rule initialized: threshold={}us",
            self.threshold_us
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

    /// The Rust struct is read straight out of the ring buffer, so a layout
    /// change that the C side does not share would silently corrupt events.
    #[test]
    fn event_layout_matches_the_bpf_struct() {
        assert_eq!(EVENT_SIZE, 184);
    }
}
