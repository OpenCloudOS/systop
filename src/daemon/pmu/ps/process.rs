// Process state model for pmu ps.
//
// Reconstructs process lifecycle from raw perf events stored in .pmu files.
// Parses FORK(7), EXIT(4), COMM(3), MMAP2(10), MMAP(1) events and builds
// a process tree with parent-child relationships.

use std::collections::HashMap;

use anyhow::Result;

use crate::daemon::pmu::core::pmu_file::PidStatsResult;
use crate::daemon::pmu::task_event_index::{MmapSlot, TaskRecord};

// perf_event_header type constants
const PERF_RECORD_MMAP: u32 = 1;
const PERF_RECORD_COMM: u32 = 3;
const PERF_RECORD_EXIT: u32 = 4;
const PERF_RECORD_FORK: u32 = 7;
const PERF_RECORD_MMAP2: u32 = 10;

/// A single memory mapping entry.
#[derive(Debug, Clone)]
pub struct MmapEntry {
    pub addr: u64,
    pub len: u64,
    pub pgoff: u64,
    pub is_exec: bool,
    pub filename: String,
}

/// Process status: alive or exited during the sampling period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStatus {
    Alive,
    Exited,
}

/// Information about a single process reconstructed from perf events.
#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub tids: Vec<u32>,
    pub comm: String,
    pub status: ProcessStatus,
    pub fork_time: u64,
    pub exit_time: u64,
    pub sample_count: u64,
    pub mmaps: Vec<MmapEntry>,
}

impl ProcessInfo {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            ppid: 0,
            tids: Vec::new(),
            comm: String::new(),
            status: ProcessStatus::Alive,
            fork_time: 0,
            exit_time: 0,
            sample_count: 0,
            mmaps: Vec::new(),
        }
    }
}

/// Process tree: all processes indexed by PID with parent-child relationships.
pub struct ProcessTree {
    /// All processes keyed by PID.
    pub processes: HashMap<u32, ProcessInfo>,
    /// Parent → children index: pid → sorted list of child pids.
    pub children_map: HashMap<u32, Vec<u32>>,
    /// Total number of raw events parsed.
    pub total_events: u64,
    /// Total number of samples.
    pub total_samples: u64,
    /// Earliest sample time (ktime ns).
    pub time_start: u64,
    /// Latest sample time (ktime ns).
    pub time_end: u64,
}

impl ProcessTree {
    /// Build a process tree from raw perf event bytes and stack samples.
    ///
    /// `raw_events` is a list of raw perf event records (each Vec<u8> starts
    /// with perf_event_header: type_(u32) + misc(u16) + size(u16)).
    ///
    /// `samples` is the list of stack samples read from ring buffers.
    pub fn build_from_raw_events(
        raw_events: &[Vec<u8>],
        stats: &PidStatsResult,
        from_ns: u64,
        to_ns: u64,
    ) -> Result<Self> {
        let mut processes: HashMap<u32, ProcessInfo> = HashMap::new();
        let mut total_events: u64 = 0;

        // Phase 1: Parse raw events to build process info
        for record in raw_events {
            if record.len() < 8 {
                continue;
            }
            let type_ = u32::from_ne_bytes([record[0], record[1], record[2], record[3]]);
            // size at [6..8] (u16) — already validated by reader

            match type_ {
                PERF_RECORD_FORK => {
                    // Layout after header(8): pid(4) + ppid(4) + tid(4) + ptid(4) + time(8)
                    if record.len() < 32 {
                        continue;
                    }
                    let pid = u32::from_ne_bytes([record[8], record[9], record[10], record[11]]);
                    let ppid = u32::from_ne_bytes([record[12], record[13], record[14], record[15]]);
                    let tid = u32::from_ne_bytes([record[16], record[17], record[18], record[19]]);
                    let time = u64::from_ne_bytes([
                        record[24], record[25], record[26], record[27], record[28], record[29],
                        record[30], record[31],
                    ]);

                    let entry = processes
                        .entry(pid)
                        .or_insert_with(|| ProcessInfo::new(pid));
                    entry.ppid = ppid;
                    if entry.fork_time == 0 || time < entry.fork_time {
                        entry.fork_time = time;
                    }
                    // Track thread IDs
                    if tid != pid && !entry.tids.contains(&tid) {
                        entry.tids.push(tid);
                    }
                    total_events += 1;
                }
                PERF_RECORD_EXIT => {
                    // Layout after header(8): pid(4) + ppid(4) + tid(4) + ptid(4) + time(8)
                    if record.len() < 32 {
                        continue;
                    }
                    let pid = u32::from_ne_bytes([record[8], record[9], record[10], record[11]]);
                    let ppid = u32::from_ne_bytes([record[12], record[13], record[14], record[15]]);
                    let tid = u32::from_ne_bytes([record[16], record[17], record[18], record[19]]);
                    let time = u64::from_ne_bytes([
                        record[24], record[25], record[26], record[27], record[28], record[29],
                        record[30], record[31],
                    ]);

                    // Only mark as exited if the main thread exits (tid == pid)
                    if tid == pid {
                        let entry = processes
                            .entry(pid)
                            .or_insert_with(|| ProcessInfo::new(pid));
                        entry.ppid = ppid;
                        entry.status = ProcessStatus::Exited;
                        entry.exit_time = time;
                    }
                    total_events += 1;
                }
                PERF_RECORD_COMM => {
                    // Layout after header(8): pid(4) + tid(4) + comm(variable, null-terminated)
                    if record.len() < 16 {
                        continue;
                    }
                    let pid = u32::from_ne_bytes([record[8], record[9], record[10], record[11]]);
                    // Read null-terminated comm string
                    let comm_bytes = &record[16..];
                    let comm_end = comm_bytes
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(comm_bytes.len());
                    let comm = String::from_utf8_lossy(&comm_bytes[..comm_end]).to_string();

                    let entry = processes
                        .entry(pid)
                        .or_insert_with(|| ProcessInfo::new(pid));
                    entry.comm = comm;
                    total_events += 1;
                }
                PERF_RECORD_MMAP => {
                    // Kernel MMAP: Layout after header(8): pid(4) + tid(4) + addr(8) + len(8) + pgoff(8)
                    //   + filename(variable, null-terminated)
                    if record.len() < 36 {
                        continue;
                    }
                    let addr = u64::from_ne_bytes([
                        record[16], record[17], record[18], record[19], record[20], record[21],
                        record[22], record[23],
                    ]);
                    let len = u64::from_ne_bytes([
                        record[24], record[25], record[26], record[27], record[28], record[29],
                        record[30], record[31],
                    ]);
                    let pgoff = u64::from_ne_bytes([
                        record[32], record[33], record[34], record[35], record[36], record[37],
                        record[38], record[39],
                    ]);
                    let filename_bytes = &record[40..];
                    let filename_end = filename_bytes
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(filename_bytes.len());
                    let filename =
                        String::from_utf8_lossy(&filename_bytes[..filename_end]).to_string();

                    let entry = processes.entry(0).or_insert_with(|| {
                        let mut p = ProcessInfo::new(0);
                        p.comm = "[kernel]".to_string();
                        p
                    });
                    entry.mmaps.push(MmapEntry {
                        addr,
                        len,
                        pgoff,
                        is_exec: true,
                        filename,
                    });
                    total_events += 1;
                }
                _ => {
                    // Unknown event type, skip
                }
            }
        }

        // Phase 2: Apply pre-aggregated per-PID sample counts and time range.
        for (&pid, &count) in &stats.pid_counts {
            let entry = processes
                .entry(pid)
                .or_insert_with(|| ProcessInfo::new(pid));
            entry.sample_count += count;
        }
        let time_start = stats.time_start;
        let time_end = stats.time_end;

        // Phase 2.5: Inherit comm from parent for processes without COMM event.
        // Walk the FORK parent chain (up to 16 levels) to find the nearest
        // ancestor with a known comm.
        let pids_needing_comm: Vec<u32> = processes
            .iter()
            .filter(|(_, info)| info.comm.is_empty())
            .map(|(&pid, _)| pid)
            .collect();
        for pid in &pids_needing_comm {
            let mut current = *pid;
            let mut resolved = String::new();
            for _ in 0..16 {
                let ppid = match processes.get(&current) {
                    Some(info) if info.ppid != current && info.ppid != 0 => info.ppid,
                    _ => break,
                };
                if let Some(parent) = processes.get(&ppid)
                    && !parent.comm.is_empty()
                {
                    resolved = parent.comm.clone();
                    break;
                }
                current = ppid;
            }
            if !resolved.is_empty() {
                processes.get_mut(pid).unwrap().comm = resolved;
            }
        }

        // Phase 2.6: For processes still without comm (e.g. ppid == pid),
        // try to inherit from a child that has a known comm.
        let still_empty: Vec<u32> = processes
            .iter()
            .filter(|(_, info)| info.comm.is_empty())
            .map(|(&pid, _)| pid)
            .collect();
        if !still_empty.is_empty() {
            // Build a temporary parent→children map
            let mut tmp_children: HashMap<u32, Vec<u32>> = HashMap::new();
            for info in processes.values() {
                if info.pid != info.ppid {
                    tmp_children.entry(info.ppid).or_default().push(info.pid);
                }
            }
            for pid in still_empty {
                if let Some(children) = tmp_children.get(&pid) {
                    for &child in children {
                        if let Some(child_info) = processes.get(&child)
                            && !child_info.comm.is_empty()
                        {
                            let comm = child_info.comm.clone();
                            processes.get_mut(&pid).unwrap().comm = comm;
                            break;
                        }
                    }
                }
            }
        }

        // Phase 2.7: Filter processes by time window [from_ns, to_ns].
        // A process is active in the window if its lifetime overlaps with it.
        if from_ns > 0 || to_ns > 0 {
            processes.retain(|_, info| {
                let born = info.fork_time; // 0 means before daemon
                let died = info.exit_time; // 0 means still alive
                let start_ok = born == 0 || born <= to_ns;
                let end_ok = died == 0 || died >= from_ns;
                start_ok && end_ok
            });
        }

        // Phase 3: Build parent-child index
        let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
        for info in processes.values() {
            if info.pid != info.ppid {
                children_map.entry(info.ppid).or_default().push(info.pid);
            }
        }
        // Sort children by PID for deterministic display
        for children in children_map.values_mut() {
            children.sort();
        }

        let total_samples = stats.total_samples;

        Ok(Self {
            processes,
            children_map,
            total_events,
            total_samples,
            time_start,
            time_end,
        })
    }

    /// Build a process tree from TaskEventIndex data (new format).
    ///
    /// Each tuple is `(TaskRecord, Vec<MmapSlot>)` from the mmap'd index.
    /// `filename_map` from the embedded metadata filename ring resolves MMAP filename.
    pub fn build_from_task_index(
        records: &[(TaskRecord, Vec<MmapSlot>)],
        filename_map: &HashMap<u64, Vec<u8>>,
        stats: &PidStatsResult,
        from_ns: u64,
        to_ns: u64,
    ) -> Result<Self> {
        let mut processes: HashMap<u32, ProcessInfo> = HashMap::new();
        let mut total_events: u64 = 0;

        // Phase 1: Build ProcessInfo from TaskRecords
        for (record, mmap2_slots) in records {
            let pid = record.tgid;
            let tid = record.id;
            let is_main = tid == pid;

            let entry = processes
                .entry(pid)
                .or_insert_with(|| ProcessInfo::new(pid));

            if is_main {
                // Main thread provides process-level info
                entry.ppid = record.ppid;
                if record.fork_time_ns > 0
                    && (entry.fork_time == 0 || record.fork_time_ns < entry.fork_time)
                {
                    entry.fork_time = record.fork_time_ns;
                }
                if !record.is_active() {
                    entry.status = ProcessStatus::Exited;
                    entry.exit_time = record.exit_time_ns;
                }
                // Set comm from record
                let comm_end = record.comm.iter().position(|&b| b == 0).unwrap_or(16);
                let comm = String::from_utf8_lossy(&record.comm[..comm_end]).to_string();
                if !comm.is_empty() {
                    entry.comm = comm;
                }
            } else {
                // Child thread: add to tids list
                if !entry.tids.contains(&tid) {
                    entry.tids.push(tid);
                }
                // Use child thread's fork_time if earlier
                if record.fork_time_ns > 0
                    && (entry.fork_time == 0 || record.fork_time_ns < entry.fork_time)
                {
                    entry.fork_time = record.fork_time_ns;
                }
            }

            // Resolve MMAP slots for this record
            for slot in mmap2_slots {
                let filename = filename_map
                    .get(&slot.filename_fp)
                    .map(|bytes| {
                        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                        String::from_utf8_lossy(&bytes[..end]).to_string()
                    })
                    .unwrap_or_default();

                entry.mmaps.push(MmapEntry {
                    addr: slot.addr,
                    len: slot.len,
                    pgoff: slot.pgoff,
                    is_exec: slot.is_exec != 0,
                    filename,
                });
            }

            total_events += 1;
        }

        // Phase 2: Apply pre-aggregated per-PID sample counts
        for (&pid, &count) in &stats.pid_counts {
            let entry = processes
                .entry(pid)
                .or_insert_with(|| ProcessInfo::new(pid));
            entry.sample_count += count;
        }
        let time_start = stats.time_start;
        let time_end = stats.time_end;

        // Phase 2.5: Inherit comm from parent for processes without COMM
        let pids_needing_comm: Vec<u32> = processes
            .iter()
            .filter(|(_, info)| info.comm.is_empty())
            .map(|(&pid, _)| pid)
            .collect();
        for pid in &pids_needing_comm {
            let mut current = *pid;
            let mut resolved = String::new();
            for _ in 0..16 {
                let ppid = match processes.get(&current) {
                    Some(info) if info.ppid != current && info.ppid != 0 => info.ppid,
                    _ => break,
                };
                if let Some(parent) = processes.get(&ppid)
                    && !parent.comm.is_empty()
                {
                    resolved = parent.comm.clone();
                    break;
                }
                current = ppid;
            }
            if !resolved.is_empty() {
                processes.get_mut(pid).unwrap().comm = resolved;
            }
        }

        // Phase 2.6: Inherit from child if still empty
        let still_empty: Vec<u32> = processes
            .iter()
            .filter(|(_, info)| info.comm.is_empty())
            .map(|(&pid, _)| pid)
            .collect();
        if !still_empty.is_empty() {
            let mut tmp_children: HashMap<u32, Vec<u32>> = HashMap::new();
            for info in processes.values() {
                if info.pid != info.ppid {
                    tmp_children.entry(info.ppid).or_default().push(info.pid);
                }
            }
            for pid in still_empty {
                if let Some(children) = tmp_children.get(&pid) {
                    for &child in children {
                        if let Some(child_info) = processes.get(&child)
                            && !child_info.comm.is_empty()
                        {
                            let comm = child_info.comm.clone();
                            processes.get_mut(&pid).unwrap().comm = comm;
                            break;
                        }
                    }
                }
            }
        }

        // Phase 2.7: Filter by time window
        if from_ns > 0 || to_ns > 0 {
            processes.retain(|_, info| {
                let born = info.fork_time;
                let died = info.exit_time;
                let start_ok = born == 0 || born <= to_ns;
                let end_ok = died == 0 || died >= from_ns;
                start_ok && end_ok
            });
        }

        // Phase 3: Build parent-child index
        let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
        for info in processes.values() {
            if info.pid != info.ppid {
                children_map.entry(info.ppid).or_default().push(info.pid);
            }
        }
        for children in children_map.values_mut() {
            children.sort();
        }

        let total_samples = stats.total_samples;

        Ok(Self {
            processes,
            children_map,
            total_events,
            total_samples,
            time_start,
            time_end,
        })
    }
    pub fn root_pids(&self) -> Vec<u32> {
        let mut roots: Vec<u32> = self
            .processes
            .keys()
            .filter(|&&pid| {
                let info = &self.processes[&pid];
                // Root if parent is not in the tree, or parent is self (pid 0/1)
                !self.processes.contains_key(&info.ppid) || info.ppid == info.pid
            })
            .copied()
            .collect();
        roots.sort();
        roots
    }

    /// Get children of a given PID.
    pub fn children_of(&self, pid: u32) -> &[u32] {
        self.children_map
            .get(&pid)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Get process info by PID.
    pub fn get(&self, pid: u32) -> Option<&ProcessInfo> {
        self.processes.get(&pid)
    }

    /// Total number of processes.
    pub fn process_count(&self) -> usize {
        self.processes.len()
    }
}
