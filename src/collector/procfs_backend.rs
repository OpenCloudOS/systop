// ProcFS backend for process collection (Layer 3 - always available fallback)
//
// Reads all process data from /proc filesystem.
// This is the current implementation, migrated to ProcessBackend trait.

use super::process_backend::{ProcessBackend, RawProcessData};
use crate::collector::zero_copy::{ProcDirScanner, dirents, parse_numeric_cstr};

/// /proc direct read backend - always available fallback
pub struct ProcfsBackend {
    proc_scanner: ProcDirScanner,
}

impl Default for ProcfsBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcfsBackend {
    pub fn new() -> Self {
        Self {
            proc_scanner: ProcDirScanner::new(),
        }
    }
}

impl ProcessBackend for ProcfsBackend {
    fn name(&self) -> &str {
        "procfs (/proc direct read)"
    }

    fn available(&self) -> bool {
        // /proc is always available on Linux
        true
    }

    fn collect_raw_threads(&mut self) -> anyhow::Result<Vec<RawProcessData>> {
        let mut result = Vec::with_capacity(2048);

        let pids = self.proc_scanner.scan_pids();

        for pid in pids {
            // Read IO data at process level (shared among threads, /proc/[pid]/io)
            let mut io_buf = [0u8; 512];
            let io_path = format!("{}/io\0", pid);
            let (proc_io_read, proc_io_write) = if let Ok(io_content) = self
                .proc_scanner
                .pread_relative_str(io_path.as_bytes(), &mut io_buf)
            {
                parse_proc_io(io_content)
            } else {
                (None, None)
            };

            // Scan /proc/{pid}/task/ for thread IDs
            let task_path = format!("{}/task\0", pid);
            let task_fd = self.proc_scanner.openat_proc(task_path.as_bytes());
            if task_fd < 0 {
                // Cannot open task dir, fall back to process-level entry
                result.push(RawProcessData {
                    pid,
                    tgid: Some(pid),
                    io_read_bytes: proc_io_read,
                    io_write_bytes: proc_io_write,
                    is_thread_view: true,
                    ..Default::default()
                });
                continue;
            }

            let mut dent_buf = vec![0u8; 4096];
            let mut found_threads = false;
            loop {
                let nread = unsafe {
                    libc::syscall(
                        libc::SYS_getdents64,
                        task_fd,
                        dent_buf.as_mut_ptr() as *mut libc::c_void,
                        dent_buf.len(),
                    )
                };
                if nread <= 0 {
                    break;
                }

                for (name_ptr, d_type) in dirents(&dent_buf, nread as usize) {
                    // Parse tid from directory name (d_type == DT_DIR == 4)
                    if d_type != 4 {
                        continue;
                    }
                    let Some(tid) = parse_numeric_cstr(name_ptr) else {
                        continue;
                    };
                    found_threads = true;
                    // For the main thread (tid == pid), IO bytes come from process level.
                    // For other threads, per-thread IO is not available via procfs,
                    // so we only attribute IO to the main thread.
                    let (io_r, io_w) = if tid == pid {
                        (proc_io_read, proc_io_write)
                    } else {
                        (Some(0), Some(0))
                    };
                    result.push(RawProcessData {
                        pid: tid,
                        tgid: Some(pid),
                        io_read_bytes: io_r,
                        io_write_bytes: io_w,
                        is_thread_view: true,
                        ..Default::default()
                    });
                }
            }
            unsafe {
                libc::close(task_fd);
            }

            // If we somehow couldn't enumerate any threads, add the process itself
            if !found_threads {
                result.push(RawProcessData {
                    pid,
                    tgid: Some(pid),
                    io_read_bytes: proc_io_read,
                    io_write_bytes: proc_io_write,
                    is_thread_view: true,
                    ..Default::default()
                });
            }
        }

        Ok(result)
    }

    fn collect_raw(&mut self) -> anyhow::Result<Vec<RawProcessData>> {
        let mut result = Vec::with_capacity(512);

        // Use ProcDirScanner for efficient PID enumeration via getdents64
        let pids = self.proc_scanner.scan_pids();

        for pid in pids {
            let mut data = RawProcessData {
                pid,
                tgid: Some(pid), // procfs only enumerates processes (tgid == pid)
                ..Default::default()
            };

            // Read IO data from /proc/{pid}/io using openat + pread (requires permission)
            let mut io_buf = [0u8; 512];
            let rel_path = format!("{}/io\0", pid);
            if let Ok(io_content) = self
                .proc_scanner
                .pread_relative_str(rel_path.as_bytes(), &mut io_buf)
            {
                let (read_bytes, write_bytes) = parse_proc_io(io_content);
                data.io_read_bytes = read_bytes;
                data.io_write_bytes = write_bytes;
            }

            result.push(data);
        }

        Ok(result)
    }
}

/// Parse the two byte counters from a `/proc/<pid>/io` snapshot.
///
/// Keeps `str::lines()` and `str::parse().ok()` semantics: a malformed value
/// yields `None` rather than a wrapped integer.
fn parse_proc_io(content: &str) -> (Option<u64>, Option<u64>) {
    let mut read_bytes = None;
    let mut write_bytes = None;
    for line in content.lines() {
        if line.starts_with("read_bytes:") {
            read_bytes = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
        } else if line.starts_with("write_bytes:") {
            write_bytes = line.split_whitespace().nth(1).and_then(|v| v.parse().ok());
        }
    }
    (read_bytes, write_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_io_keeps_the_original_option_semantics() {
        assert_eq!(
            parse_proc_io("read_bytes: 12\nwrite_bytes: 34\n"),
            (Some(12), Some(34))
        );
        assert_eq!(parse_proc_io("read_bytes: nope\n"), (None, None));
        assert_eq!(parse_proc_io("other: 1\n"), (None, None));
    }
}
