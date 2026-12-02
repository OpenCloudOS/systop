// Shared helpers for trigger rules.
//
// Every trigger rule we write follows the same recipe:
//
//   1. Embed a pre-compiled BPF object file (`include_bytes!`) at an aligned
//      static buffer so aya can parse it in-place.
//   2. Parse a C-style event struct coming out of a ring buffer.
//   3. Null-terminate the 16-byte `comm[TASK_COMM_LEN]` field into a Rust
//      `String`.
//   4. Optionally filter events by the configured `filter_comm` /
//      `exclude_comm` strings.
//
// This module provides the shared primitives for steps (1), (3) and (4) so
// individual rules can focus on the event struct and field formatting.

use anyhow::Result;

use super::TriggerRuleConfig;
use super::bpf_loader::inner::{LoadedTriggerProg, TracepointSpec};
use super::kallsyms::KallsymsResolver;

/// Kernel stack depth captured by the BPF programs (must match the C side).
pub(crate) const MAX_STACK_DEPTH: usize = 16;

/// Default latency threshold for a rule with no configured `threshold_us`.
pub(crate) const DEFAULT_THRESHOLD_US: u64 = 10_000;

/// Durations at or above this value (ms) are reported as Critical.
pub(crate) const CRITICAL_DURATION_MS: f64 = 100.0;

/// Name of the BPF ring buffer map shared by every trigger rule.
pub(crate) const EVENT_RING_NAME: &str = "events";

/// Extract a null-terminated C string from a fixed-size byte array.
///
/// The bytes after the first `\0` are ignored; non-UTF-8 bytes are replaced
/// with `U+FFFD` via `String::from_utf8_lossy`.
#[inline]
pub(crate) fn cstr_from_bytes(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).to_string()
}

/// Load the symbol resolver, leaving the rule usable with raw addresses on failure.
///
/// Returning `None` lets the caller keep any resolver it already holds.
pub(crate) fn load_kallsyms(rule_name: &str) -> Option<KallsymsResolver> {
    match KallsymsResolver::load() {
        Ok(resolver) => Some(resolver),
        Err(e) => {
            log::warn!(
                "{rule_name}: failed to load kallsyms (stack traces will show raw addresses): {e:#}"
            );
            None
        }
    }
}

/// Load and attach a rule's BPF program with the shared threshold global.
pub(crate) fn load_prog(
    threshold_us: u64,
    bpf_obj: &[u8],
    tracepoints: &[TracepointSpec],
) -> Result<LoadedTriggerProg> {
    let threshold_ns: u64 = threshold_us * 1_000;
    LoadedTriggerProg::load(
        bpf_obj,
        &[("threshold_ns", &threshold_ns.to_le_bytes())],
        tracepoints,
    )
}

/// Format a captured kernel stack as `func+0x10 <- func2+0x20`.
pub(crate) fn format_stack_trace(
    addrs: &[u64; MAX_STACK_DEPTH],
    depth: u32,
    kallsyms: Option<&KallsymsResolver>,
) -> String {
    let depth = (depth as usize).min(MAX_STACK_DEPTH);
    if depth == 0 {
        return String::new();
    }
    let frames = addrs[..depth].iter().filter(|&&addr| addr != 0);
    match kallsyms {
        Some(resolver) => frames
            .map(|&addr| resolver.resolve(addr))
            .collect::<Vec<_>>()
            .join(" <- "),
        None => frames
            .map(|addr| format!("0x{addr:x}"))
            .collect::<Vec<_>>()
            .join(" <- "),
    }
}

/// Comm-based include/exclude filter built from a `TriggerRuleConfig`.
///
/// Semantics (matching the legacy hand-rolled code in every rule):
/// * If `filter_comm` is set, the event's `comm` must *contain* it as a
///   substring to be accepted.
/// * Any non-empty `exclude_comm` entry that appears as a substring in
///   `comm` causes the event to be dropped.
///
/// A `CommFilter` built from an empty/None config accepts every event.
pub(crate) struct CommFilter {
    filter: Option<String>,
    excludes: Vec<String>,
}

impl CommFilter {
    /// Build a `CommFilter` from a rule config.
    pub(crate) fn from_config(config: &TriggerRuleConfig) -> Self {
        let filter = config.filter_comm.clone().filter(|s| !s.is_empty());
        let excludes = config
            .exclude_comm
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self { filter, excludes }
    }

    /// Return `true` if the given `comm` passes the filter.
    #[inline]
    pub(crate) fn accept(&self, comm: &str) -> bool {
        if let Some(ref needle) = self.filter
            && !comm.contains(needle.as_str())
        {
            return false;
        }
        if self.excludes.iter().any(|ex| comm.contains(ex.as_str())) {
            return false;
        }
        true
    }
}

/// Embed a pre-compiled BPF object file as an 8-byte-aligned `&'static [u8]`.
///
/// aya requires BPF object data to be 8-byte-aligned in memory; a raw
/// `include_bytes!("…")` only guarantees the alignment of `u8` (= 1). This
/// macro wraps the bytes in a `#[repr(C, align(8))]` struct so the
/// resulting slice has the required alignment.
///
/// # Note on path resolution
///
/// `include_bytes!` resolves its argument relative to the **source file
/// that invokes this macro**, not relative to `common.rs`. Callers in
/// `trigger/*.rs` therefore use paths like `"../../../bpf/foo.bpf.o"`
/// exactly as they would have written by hand.
///
/// # Example
///
/// ```ignore
/// const BPF_OBJ: &[u8] = aligned_bpf!("../../../bpf/sched_delay.bpf.o");
/// ```
#[macro_export]
macro_rules! __trigger_aligned_bpf {
    ($path:literal) => {{
        #[repr(C, align(8))]
        struct __AlignedBpfObj {
            data: [u8; include_bytes!($path).len()],
        }
        static __ALIGNED_OBJ: __AlignedBpfObj = __AlignedBpfObj {
            data: *include_bytes!($path),
        };
        &__ALIGNED_OBJ.data as &'static [u8]
    }};
}
pub(crate) use __trigger_aligned_bpf as aligned_bpf;

/// Generate the shared `TriggerRule` state accessors for a rule that stores
/// `bpf_prog` / `is_available` and has an inherent `parse_event`.
///
/// The calling module must import `TriggerEvent` and `EVENT_RING_NAME`.
macro_rules! impl_rule_state {
    () => {
        fn available_flag(&self) -> bool {
            self.is_available
        }

        fn set_available_flag(&mut self, available: bool) {
            self.is_available = available;
        }

        fn drain_raw(&mut self) -> Vec<Vec<u8>> {
            self.bpf_prog
                .as_mut()
                .map(|prog| prog.drain_ring_buf(EVENT_RING_NAME))
                .unwrap_or_default()
        }

        fn ring_buf_fd(&mut self) -> Option<std::os::unix::io::RawFd> {
            self.bpf_prog
                .as_mut()
                .and_then(|prog| prog.ring_buf_fd(EVENT_RING_NAME))
        }

        fn clear_prog(&mut self) {
            self.bpf_prog.take();
        }

        fn decode_event(&mut self, data: &[u8]) -> Option<TriggerEvent> {
            self.parse_event(data)
        }
    };
}
pub(crate) use impl_rule_state;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_trace_skips_zero_frames_and_caps_depth() {
        let mut addrs = [0u64; MAX_STACK_DEPTH];
        addrs[0] = 0x10;
        addrs[1] = 0;
        addrs[2] = 0x20;
        assert_eq!(format_stack_trace(&addrs, 3, None), "0x10 <- 0x20");
        assert_eq!(format_stack_trace(&addrs, 0, None), "");
        assert_eq!(format_stack_trace(&addrs, 999, None), "0x10 <- 0x20");
    }

    #[test]
    fn shared_constants_match_the_bpf_side() {
        assert_eq!(DEFAULT_THRESHOLD_US, 10_000);
        assert_eq!(CRITICAL_DURATION_MS, 100.0);
        assert_eq!(EVENT_RING_NAME, "events");
    }
}
