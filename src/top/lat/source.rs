// Latency histogram eBPF sources: load bio_latency / runq_latency BPF objects,
// attach tracepoints, and read the in-kernel histogram maps into HistSeries.
//
// Unlike the trigger subsystem (ring buffers), these programs accumulate log2
// histograms in BPF maps; we read them with aya's typed map APIs and fold
// per-CPU values in user space.

#[cfg(feature = "ebpf")]
use std::collections::HashMap;

use super::hist::HistSeries;
#[cfg(feature = "ebpf")]
use super::hist::NUM_SLOTS;

/// Whether eBPF latency collection is available (loaded successfully).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceState {
    /// Not yet initialized.
    #[allow(dead_code)]
    Uninit,
    /// Loaded and attached.
    Active,
    /// Failed to load/attach (e.g. no privilege, kernel too old).
    Unavailable,
}

/// A latency histogram source backed by an eBPF program.
pub trait HistogramSource {
    #[allow(dead_code)]
    fn name(&self) -> &str;
    fn state(&self) -> SourceState;
    /// Read current map state, returning per-interval deltas as labelled series.
    fn sample(&mut self) -> Vec<HistSeries>;
}

#[cfg(feature = "ebpf")]
mod ebpf_impl {
    use super::*;
    use aya::maps::{HashMap as AyaHashMap, MapData, PerCpuArray};
    use aya::programs::TracePoint;
    use aya::{Ebpf, EbpfLoader};

    /// Embed a pre-compiled BPF object as an 8-byte-aligned &'static [u8]
    /// (aya requires 8-byte alignment; include_bytes! only guarantees 1).
    macro_rules! aligned_bpf {
        ($path:literal) => {{
            #[repr(C, align(8))]
            struct AlignedObj {
                data: [u8; include_bytes!($path).len()],
            }
            static OBJ: AlignedObj = AlignedObj {
                data: *include_bytes!($path),
            };
            &OBJ.data as &'static [u8]
        }};
    }

    const BIO_OBJ: &[u8] = aligned_bpf!("../../../bpf/bio_latency.bpf.o");
    const RUNQ_OBJ: &[u8] = aligned_bpf!("../../../bpf/runq_latency.bpf.o");

    /// Histogram key matching `struct hist_key` in bio_latency.bpf.c.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HistKey {
        dev: u32,
        rwflag: u32,
    }
    unsafe impl aya::Pod for HistKey {}

    /// Histogram value matching `struct hist` (slots[64]).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HistValue {
        slots: [u64; NUM_SLOTS],
    }
    unsafe impl aya::Pod for HistValue {}

    fn bump_memlock() {
        let rlim = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };
    }

    /// Load an ELF and attach the given (prog, category, tracepoint) specs.
    fn load_and_attach(obj: &'static [u8], tps: &[(&str, &str, &str)]) -> anyhow::Result<Ebpf> {
        bump_memlock();
        let mut ebpf = EbpfLoader::new().load(obj)?;
        for (prog_name, cat, tp) in tps {
            let prog: &mut TracePoint = ebpf
                .program_mut(prog_name)
                .ok_or_else(|| anyhow::anyhow!("program '{}' not found", prog_name))?
                .try_into()?;
            prog.load()?;
            prog.attach(cat, tp)?;
        }
        Ok(ebpf)
    }

    // ---------------- bio latency ----------------

    pub struct BioSource {
        ebpf: Option<Ebpf>,
        state: SourceState,
        /// dev_t -> device name, from /proc/diskstats.
        dev_names: HashMap<u32, String>,
        /// previous cumulative buckets keyed by (dev,rw).
        prev: HashMap<(u32, u32), [u64; NUM_SLOTS]>,
    }

    impl Default for BioSource {
        fn default() -> Self {
            Self::new()
        }
    }

    impl BioSource {
        pub fn new() -> Self {
            let (ebpf, state) = match load_and_attach(
                BIO_OBJ,
                &[
                    ("handle_issue", "block", "block_rq_issue"),
                    ("handle_complete", "block", "block_rq_complete"),
                ],
            ) {
                Ok(e) => (Some(e), SourceState::Active),
                Err(e) => {
                    log::warn!("bio_latency eBPF unavailable: {:#}", e);
                    (None, SourceState::Unavailable)
                }
            };
            Self {
                ebpf,
                state,
                dev_names: read_diskstats_devmap(),
                prev: HashMap::new(),
            }
        }

        fn dev_label(&self, dev: u32, rw: u32) -> String {
            let name = self
                .dev_names
                .get(&dev)
                .cloned()
                .unwrap_or_else(|| format!("{}:{}", dev >> 20, dev & 0xfffff));
            let dir = if rw == 1 { "write" } else { "read" };
            format!("{} {}", name, dir)
        }
    }

    impl HistogramSource for BioSource {
        fn name(&self) -> &str {
            "bio"
        }
        fn state(&self) -> SourceState {
            self.state
        }
        fn sample(&mut self) -> Vec<HistSeries> {
            // Phase 1: read the map and compute per-key deltas while the map
            // borrow (derived from self.ebpf) is live. Collect raw results.
            let mut raw: Vec<((u32, u32), [u64; NUM_SLOTS])> = Vec::new();
            {
                let ebpf = match self.ebpf.as_mut() {
                    Some(e) => e,
                    None => return Vec::new(),
                };
                let map = match ebpf.map("hists") {
                    Some(m) => m,
                    None => return Vec::new(),
                };
                let hists: AyaHashMap<&MapData, HistKey, HistValue> =
                    match AyaHashMap::try_from(map) {
                        Ok(h) => h,
                        Err(_) => return Vec::new(),
                    };
                let keys: Vec<HistKey> = hists.keys().filter_map(|k| k.ok()).collect();
                for key in keys {
                    let val = match hists.get(&key, 0) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let id = (key.dev, key.rwflag);
                    let prev = self.prev.entry(id).or_insert([0u64; NUM_SLOTS]);
                    let mut delta = [0u64; NUM_SLOTS];
                    let mut any = false;
                    for i in 0..NUM_SLOTS {
                        delta[i] = val.slots[i].saturating_sub(prev[i]);
                        if delta[i] > 0 {
                            any = true;
                        }
                        prev[i] = val.slots[i];
                    }
                    if any {
                        raw.push((id, delta));
                    }
                }
            }
            // Phase 2: the map borrow is released; build labelled series.
            raw.into_iter()
                .map(|((dev, rw), delta)| HistSeries::new(self.dev_label(dev, rw), delta))
                .collect()
        }
    }

    // ---------------- runq latency ----------------

    pub struct RunqSource {
        ebpf: Option<Ebpf>,
        state: SourceState,
        prev: [u64; NUM_SLOTS],
    }

    impl Default for RunqSource {
        fn default() -> Self {
            Self::new()
        }
    }

    impl RunqSource {
        pub fn new() -> Self {
            let (ebpf, state) = match load_and_attach(
                RUNQ_OBJ,
                &[
                    ("handle_wakeup", "sched", "sched_wakeup"),
                    ("handle_wakeup_new", "sched", "sched_wakeup_new"),
                    ("handle_switch", "sched", "sched_switch"),
                ],
            ) {
                Ok(e) => (Some(e), SourceState::Active),
                Err(e) => {
                    log::warn!("runq_latency eBPF unavailable: {:#}", e);
                    (None, SourceState::Unavailable)
                }
            };
            Self {
                ebpf,
                state,
                prev: [0u64; NUM_SLOTS],
            }
        }
    }

    impl HistogramSource for RunqSource {
        fn name(&self) -> &str {
            "runq"
        }
        fn state(&self) -> SourceState {
            self.state
        }
        fn sample(&mut self) -> Vec<HistSeries> {
            let ebpf = match self.ebpf.as_mut() {
                Some(e) => e,
                None => return Vec::new(),
            };
            let map = match ebpf.map("hist") {
                Some(m) => m,
                None => return Vec::new(),
            };
            // PERCPU_ARRAY<u64> with NUM_SLOTS entries; sum each slot across CPUs.
            let arr: PerCpuArray<&MapData, u64> = match PerCpuArray::try_from(map) {
                Ok(a) => a,
                Err(_) => return Vec::new(),
            };
            let mut cur = [0u64; NUM_SLOTS];
            for slot in 0..NUM_SLOTS {
                if let Ok(percpu) = arr.get(&(slot as u32), 0) {
                    let sum: u64 = percpu.iter().copied().sum();
                    cur[slot] = sum;
                }
            }
            let mut delta = [0u64; NUM_SLOTS];
            let mut any = false;
            for i in 0..NUM_SLOTS {
                delta[i] = cur[i].saturating_sub(self.prev[i]);
                if delta[i] > 0 {
                    any = true;
                }
                self.prev[i] = cur[i];
            }
            if any {
                vec![HistSeries::new("global".to_string(), delta)]
            } else {
                vec![HistSeries::new("global".to_string(), [0u64; NUM_SLOTS])]
            }
        }
    }

    /// Build a dev_t -> name map from /proc/diskstats. dev_t packs as
    /// (major << 20) | minor, matching the kernel tracepoint's dev field.
    fn read_diskstats_devmap() -> HashMap<u32, String> {
        let mut map = HashMap::new();
        if let Ok(content) = std::fs::read_to_string("/proc/diskstats") {
            for line in content.lines() {
                let mut f = line.split_whitespace();
                let major: u32 = match f.next().and_then(|s| s.parse().ok()) {
                    Some(v) => v,
                    None => continue,
                };
                let minor: u32 = match f.next().and_then(|s| s.parse().ok()) {
                    Some(v) => v,
                    None => continue,
                };
                if let Some(name) = f.next() {
                    let dev = (major << 20) | (minor & 0xfffff);
                    map.insert(dev, name.to_string());
                }
            }
        }
        map
    }
}

#[cfg(feature = "ebpf")]
pub use ebpf_impl::{BioSource, RunqSource};

// ---------------- non-ebpf fallback stubs ----------------

#[cfg(not(feature = "ebpf"))]
mod stub_impl {
    use super::*;

    pub struct BioSource;
    impl BioSource {
        pub fn new() -> Self {
            Self
        }
    }
    impl HistogramSource for BioSource {
        fn name(&self) -> &str {
            "bio"
        }
        fn state(&self) -> SourceState {
            SourceState::Unavailable
        }
        fn sample(&mut self) -> Vec<HistSeries> {
            Vec::new()
        }
    }

    pub struct RunqSource;
    impl RunqSource {
        pub fn new() -> Self {
            Self
        }
    }
    impl HistogramSource for RunqSource {
        fn name(&self) -> &str {
            "runq"
        }
        fn state(&self) -> SourceState {
            SourceState::Unavailable
        }
        fn sample(&mut self) -> Vec<HistSeries> {
            Vec::new()
        }
    }
}

#[cfg(not(feature = "ebpf"))]
pub use stub_impl::{BioSource, RunqSource};
