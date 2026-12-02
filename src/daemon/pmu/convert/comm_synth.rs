// COMM synthesis + kernel text range discovery helpers for the
// `.pmu → perf.data` converter.

/// Build a raw `PERF_RECORD_COMM` byte sequence for a synthesized comm
/// record. The `time` argument drives the sample_id tail: setting a time
/// strictly AFTER the tid's FORK record is critical — perf report's
/// `thread__fork()` inherits the parent's comm into the child at FORK
/// time, which would otherwise overwrite a `time=0` synthesized COMM
/// (placed "before all real events"). The caller passes
/// `fork_time + 1 ns` to guarantee ordering.
pub(super) fn build_raw_comm_event_for_synth(pid: u32, tid: u32, comm: &str, time: u64) -> Vec<u8> {
    let comm_bytes = comm.as_bytes();
    let aligned_len = (comm_bytes.len() + 1 + 7) & !7;
    // Body layout: header(8) + pid(4) + tid(4) + comm(aligned_len)
    // Trailing sample_id (because perf.data attr has sample_id_all = 1):
    //     pid/tid : 8   (PERF_SAMPLE_TID)
    //     time    : 8   (PERF_SAMPLE_TIME)
    //     cpu/res : 8   (PERF_SAMPLE_CPU)
    const SAMPLE_ID_LEN: usize = 24;
    let total_size = 8 + 8 + aligned_len + SAMPLE_ID_LEN;
    let mut buf = vec![0u8; total_size];
    buf[0..4].copy_from_slice(&3u32.to_ne_bytes());
    buf[4..6].copy_from_slice(&0u16.to_ne_bytes());
    buf[6..8].copy_from_slice(&(total_size as u16).to_ne_bytes());
    buf[8..12].copy_from_slice(&pid.to_ne_bytes());
    buf[12..16].copy_from_slice(&tid.to_ne_bytes());
    buf[16..16 + comm_bytes.len()].copy_from_slice(comm_bytes);
    // sample_id tail: pid, tid, time, cpu=0, res=0.
    let tail = 8 + 8 + aligned_len;
    buf[tail..tail + 4].copy_from_slice(&pid.to_ne_bytes());
    buf[tail + 4..tail + 8].copy_from_slice(&tid.to_ne_bytes());
    buf[tail + 8..tail + 16].copy_from_slice(&time.to_ne_bytes());
    // bytes [tail+16..tail+24] stay zero (cpu=0, res=0).
    buf
}

/// Read kernel text address range from /proc/kallsyms.
///
/// Parses _text and _etext symbols to determine the precise kernel
/// code range. Falls back to a reasonable default if kallsyms is
/// not readable (e.g., kptr_restrict=2 or non-root).
///
/// Returns (start_addr, length).
pub(super) fn read_kernel_text_range() -> (u64, u64) {
    // Default: x86_64 typical kernel text range
    const DEFAULT_KTEXT_ADDR: u64 = 0xffff_ffff_8100_0000;
    const DEFAULT_KTEXT_LEN: u64 = 0x0200_0000; // 32MB

    let content = match std::fs::read_to_string("/proc/kallsyms") {
        Ok(c) => c,
        Err(_) => {
            log::warn!("Cannot read /proc/kallsyms, using default kernel text range");
            return (DEFAULT_KTEXT_ADDR, DEFAULT_KTEXT_LEN);
        }
    };

    let mut text_addr: Option<u64> = None;
    let mut etext_addr: Option<u64> = None;

    for line in content.lines() {
        let mut parts = line.splitn(4, ' ');
        let addr_str = match parts.next() {
            Some(s) => s,
            None => continue,
        };
        let _type = parts.next(); // skip type
        let name = match parts.next() {
            Some(s) => s,
            None => continue,
        };

        let addr = match u64::from_str_radix(addr_str, 16) {
            Ok(a) if a > 0 => a,
            _ => continue, // skip zero addresses (kptr_restrict)
        };

        match name {
            "_text" => text_addr = Some(addr),
            "_etext" => etext_addr = Some(addr),
            _ => {}
        }

        if text_addr.is_some() && etext_addr.is_some() {
            break;
        }
    }

    match (text_addr, etext_addr) {
        (Some(start), Some(end)) if end > start => {
            let len = end - start;
            log::info!(
                "Kernel text range: 0x{:x} - 0x{:x} ({:.1} MB)",
                start,
                end,
                len as f64 / (1024.0 * 1024.0),
            );
            (start, len)
        }
        (Some(start), _) => {
            // Have _text but not _etext, use default length
            log::info!("Kernel _text at 0x{:x}, using default length", start);
            (start, DEFAULT_KTEXT_LEN)
        }
        _ => {
            log::warn!(
                "Cannot determine kernel text range from /proc/kallsyms (kptr_restrict?), using default"
            );
            (DEFAULT_KTEXT_ADDR, DEFAULT_KTEXT_LEN)
        }
    }
}
