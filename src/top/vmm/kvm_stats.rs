// KVM statistics collector with zero-copy optimization
// Lock-free design using ownership and borrowing

use super::collector::Pid;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::collector::zero_copy::{BatchFileReader, parse_u64_fast};

/// Optimized KVM statistics collector
/// Uses zero-copy file reading and path caching
pub struct KvmStatsCollector {
    reader: BatchFileReader,
    kvm_debug_path: PathBuf,
    cached_paths: HashMap<Pid, Vec<String>>,
    cached_pids: Vec<Pid>,
    last_scan_time: Instant,
    scan_interval: Duration,
}

impl KvmStatsCollector {
    pub fn new() -> Self {
        Self {
            reader: BatchFileReader::new(),
            kvm_debug_path: PathBuf::from("/sys/kernel/debug/kvm"),
            cached_paths: HashMap::with_capacity(32),
            cached_pids: Vec::with_capacity(32),
            last_scan_time: Instant::now() - Duration::from_secs(10),
            scan_interval: Duration::from_secs(5),
        }
    }

    /// Scan for KVM PIDs with caching (lock-free)
    pub fn scan_kvm_pids(&mut self) -> Vec<Pid> {
        let now = Instant::now();

        // Use cached PIDs if scan interval hasn't elapsed
        if now.duration_since(self.last_scan_time) < self.scan_interval
            && !self.cached_pids.is_empty()
        {
            return self.cached_pids.clone();
        }

        self.last_scan_time = now;
        let mut pids = Vec::with_capacity(32);

        if let Ok(entries) = std::fs::read_dir(&self.kvm_debug_path) {
            for entry in entries.flatten() {
                if let Some(dir_name) = entry.file_name().to_str()
                    && let Some(pid_str) = dir_name.split('-').next()
                    && let Ok(pid_num) = pid_str.parse::<usize>()
                {
                    pids.push(Pid::from(pid_num));
                }
            }
        }

        self.cached_pids = pids.clone();
        pids
    }

    /// Collect VM exit statistics using zero-copy
    pub fn collect_stats(&mut self, pid: Pid) -> HashMap<String, u64> {
        let mut stats = HashMap::with_capacity(16);

        // Build paths if not cached
        let paths = self.get_or_build_paths(pid).clone();

        // Zero-copy file reading
        for path in &paths {
            if let Ok(content) = self.reader.reader.read_file(path) {
                let value = parse_u64_fast(content);

                if let Some(filename) = std::path::Path::new(path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    && value > 0
                {
                    stats.insert(filename.to_string(), value);
                }
            }
        }

        stats
    }

    /// Get or build file paths for a PID
    fn get_or_build_paths(&mut self, pid: Pid) -> &Vec<String> {
        if !self.cached_paths.contains_key(&pid) {
            let paths = self.build_paths_for_pid(pid);
            self.cached_paths.insert(pid, paths);
        }

        self.cached_paths.get(&pid).unwrap()
    }

    /// Build list of file paths for a PID
    fn build_paths_for_pid(&self, pid: Pid) -> Vec<String> {
        let mut paths = Vec::with_capacity(16);
        let dir_pattern = format!("{}-", pid);

        if let Ok(entries) = std::fs::read_dir(&self.kvm_debug_path) {
            for entry in entries.flatten() {
                if let Some(dir_name) = entry.file_name().to_str()
                    && dir_name.starts_with(&dir_pattern)
                {
                    let base_path = entry.path();

                    #[cfg(target_arch = "x86_64")]
                    {
                        let files = [
                            "exits",
                            "halt_exits",
                            "irq_exits",
                            "io_exits",
                            "mmio_exits",
                            "kvm_msr_write",
                            "host_state_reload",
                            "insn_emulation",
                        ];
                        for file in &files {
                            paths.push(base_path.join(file).to_string_lossy().to_string());
                        }
                    }

                    #[cfg(target_arch = "aarch64")]
                    {
                        let files = [
                            "exits",
                            "hvc_exit_stat",
                            "mmio_exit_kernel",
                            "mmio_exit_user",
                            "wfe_exit_stat",
                            "wfi_exit_stat",
                        ];
                        for file in &files {
                            paths.push(base_path.join(file).to_string_lossy().to_string());
                        }
                    }

                    break;
                }
            }
        }

        paths
    }

    /// Collect all debug files for detailed view
    pub fn collect_all_files(&mut self, pid: Pid) -> Vec<(String, u64)> {
        let mut results = Vec::new();

        if let Ok(entries) = std::fs::read_dir(&self.kvm_debug_path) {
            for entry in entries.flatten() {
                if let Some(dir_name) = entry.file_name().to_str()
                    && dir_name.starts_with(&format!("{}-", pid))
                {
                    if let Ok(file_entries) = std::fs::read_dir(entry.path()) {
                        for file_entry in file_entries.flatten() {
                            let file_name = file_entry.file_name().to_string_lossy().to_string();
                            let file_path = file_entry.path().to_string_lossy().to_string();

                            if let Ok(content) = self.reader.reader.read_file(&file_path) {
                                // 跳过文本转储类文件（aarch64 的 `vgic-state`
                                // 是一段可读的状态 dump，不是计数器）
                                if !is_counter_file(&file_name, content) {
                                    continue;
                                }
                                let value = parse_u64_fast(content);
                                results.push((file_name, value));
                            }
                        }
                    }
                    break;
                }
            }
        }

        results
    }

    /// Clear cached paths for inactive PIDs
    pub fn cleanup_cache(&mut self, active_pids: &[Pid]) {
        self.cached_paths.retain(|pid, _| active_pids.contains(pid));
        self.reader.clear_cache();
    }

    /// Calculate delta statistics (lock-free)
    #[inline]
    pub fn calculate_delta(
        &self,
        current: &HashMap<String, u64>,
        previous: &HashMap<String, u64>,
    ) -> HashMap<String, u64> {
        let mut delta = HashMap::with_capacity(current.len());

        for (key, &current_value) in current.iter() {
            let prev_value = previous.get(key).copied().unwrap_or(0);
            delta.insert(key.clone(), current_value.saturating_sub(prev_value));
        }

        delta
    }
}

impl Default for KvmStatsCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// KVM debugfs 里不是计数器的文件（文本 dump），读出来没有意义。
///
/// aarch64 的 `vgic-state`（VGIC 状态 dump）就是典型：它的内容是文本，
/// 解析成 0，混在计数器列表里纯属噪音。
const NON_COUNTER_FILES: &[&str] = &["vgic-state"];

/// 是否是可累加的计数器文件：按名字排除已知 dump，并要求内容是纯数字。
fn is_counter_file(file_name: &str, content: &str) -> bool {
    if NON_COUNTER_FILES.contains(&file_name) {
        return false;
    }
    let s = content.trim();
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || b == b'\n' || b == b' ')
}

/// Statistics cache with automatic cleanup (lock-free)
pub struct StatsCache {
    cache: HashMap<Pid, HashMap<String, u64>>,
    max_entries: usize,
}

impl StatsCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            cache: HashMap::with_capacity(max_entries),
            max_entries,
        }
    }

    #[inline]
    pub fn get(&self, pid: &Pid) -> Option<&HashMap<String, u64>> {
        self.cache.get(pid)
    }

    pub fn insert(&mut self, pid: Pid, stats: HashMap<String, u64>) {
        if self.cache.len() >= self.max_entries {
            // Simple eviction: remove first entry
            if let Some(&first_key) = self.cache.keys().next() {
                self.cache.remove(&first_key);
            }
        }
        self.cache.insert(pid, stats);
    }

    pub fn cleanup(&mut self, active_pids: &[Pid]) {
        self.cache.retain(|pid, _| active_pids.contains(pid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stats_cache() {
        let mut cache = StatsCache::new(2);
        let pid1 = Pid::from(100u32);
        let pid2 = Pid::from(200u32);

        cache.insert(pid1, HashMap::new());
        cache.insert(pid2, HashMap::new());

        assert!(cache.get(&pid1).is_some());
        assert!(cache.get(&pid2).is_some());
    }

    #[test]
    fn non_counter_files_are_filtered_out() {
        assert!(!is_counter_file("vgic-state", "SPI 0 ...\n"));
        assert!(is_counter_file("exits", "14929591\n"));
        assert!(is_counter_file("hvc_exit_stat", "22\n"));
        // 空文件与非数字内容同样跳过
        assert!(!is_counter_file("exits", ""));
        assert!(!is_counter_file("exits", "not a number"));
    }

    #[test]
    fn test_delta_calculation() {
        let collector = KvmStatsCollector::new();

        let mut current = HashMap::new();
        current.insert("exits".to_string(), 100);

        let mut previous = HashMap::new();
        previous.insert("exits".to_string(), 50);

        let delta = collector.calculate_delta(&current, &previous);
        assert_eq!(delta.get("exits"), Some(&50));
    }
}
