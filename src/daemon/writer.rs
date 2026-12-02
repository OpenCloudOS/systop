// File writer backends for daemon mode
//
// Provides two I/O backends:
//
// 1. SyscallFileWriter — buffered write(2) syscall-based appender, used by the
//    trigger subsystem for structured event log files.
// 2. MmapRingWriter    — mmap(MAP_SHARED) based fixed-region writer used by
//    the PMU ring buffer hot path (zero-syscall memcpy writes).
//
// Older experimental backends (`IoUringFileWriter`, unified `FileWriter`
// enum) have been removed: nothing in the codebase used them besides the
// benchmark harness, which now calls `SyscallFileWriter` directly.

use std::fs::File;
use std::io::{self, SeekFrom};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use anyhow::{Context, Result};

use crate::daemon::mapping::FileMapping;

// ============================================================================
// SyscallFileWriter — buffered write(2) syscall-based file writer
// ============================================================================

/// Write buffer capacity for SyscallFileWriter.
/// Data is accumulated here, then flushed via write(2) syscall.
const SYSCALL_BUF_CAPACITY: usize = 256 * 1024;

/// Buffered file writer using standard write(2) / pwrite(2) syscalls.
///
/// Data is accumulated in a userspace buffer and written to the kernel via
/// pwrite(2) on flush.
///
/// ## Architecture
///
/// ```text
/// write(data) → buf.extend_from_slice(data)   [pure memcpy, ~10ns]
/// flush()     → pwrite(fd, buf, offset)        [syscall, ~2-5us]
/// ```
pub struct SyscallFileWriter {
    /// The underlying file
    file: File,
    /// Userspace write buffer
    buf: Vec<u8>,
    /// Current file write offset (advanced after each flush)
    offset: usize,
    /// High-water mark: maximum offset ever written to
    high_water_mark: usize,
}

impl SyscallFileWriter {
    /// Create a new SyscallFileWriter for the given path (truncates existing files).
    pub fn create(path: &Path) -> Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("failed to create file: {:?}", path))?;

        Ok(Self {
            file,
            buf: Vec::with_capacity(SYSCALL_BUF_CAPACITY),
            offset: 0,
            high_water_mark: 0,
        })
    }

    /// Open a file for appending.
    pub fn open_append(path: &Path) -> Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .with_context(|| format!("failed to open file for append: {:?}", path))?;

        let existing_len = file.metadata().map(|m| m.len()).unwrap_or(0) as usize;

        Ok(Self {
            file,
            buf: Vec::with_capacity(SYSCALL_BUF_CAPACITY),
            offset: existing_len,
            high_water_mark: existing_len,
        })
    }

    /// Write data into the userspace buffer (hot path).
    ///
    /// Pure memcpy — no system calls until flush().
    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Flush the buffer to disk via pwrite(2).
    ///
    /// Uses `FileExt::write_all_at` which internally calls pwrite(2)
    /// with automatic short-write retry.
    pub fn flush(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }

        self.file
            .write_all_at(&self.buf, self.offset as u64)
            .context("pwrite failed")?;

        self.offset += self.buf.len();
        if self.offset > self.high_water_mark {
            self.high_water_mark = self.offset;
        }
        self.buf.clear();

        Ok(())
    }

    /// Sync all data to disk (flush + fsync).
    pub fn sync_all(&mut self) -> Result<()> {
        self.flush()?;
        self.file
            .set_len(self.high_water_mark as u64)
            .context("ftruncate to actual size failed")?;
        self.file.sync_all().context("fsync failed")?;
        Ok(())
    }

    /// Get current write position.
    pub fn position(&self) -> u64 {
        (self.offset + self.buf.len()) as u64
    }

    /// Seek to a position.
    ///
    /// Flushes any pending buffer first, since the buffer is position-dependent.
    pub fn seek(&mut self, pos: SeekFrom) -> Result<u64> {
        self.flush()?;

        let new_offset = match pos {
            SeekFrom::Start(p) => p as usize,
            SeekFrom::Current(delta) => {
                if delta >= 0 {
                    self.offset + delta as usize
                } else {
                    self.offset
                        .checked_sub((-delta) as usize)
                        .context("seek before start of file")?
                }
            }
            SeekFrom::End(delta) => {
                if delta >= 0 {
                    self.high_water_mark + delta as usize
                } else {
                    self.high_water_mark
                        .checked_sub((-delta) as usize)
                        .context("seek before start of file")?
                }
            }
        };
        self.offset = new_offset;
        Ok(new_offset as u64)
    }

    /// Get mutable reference to underlying file.
    pub fn get_mut(&mut self) -> &mut File {
        &mut self.file
    }

    /// Get buffered byte count.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Get the total number of bytes that are pending (same as buffered_len for syscall backend).
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    /// No-op for syscall backend (no inflight I/O).
    pub fn wait_inflight(&mut self) -> Result<()> {
        Ok(())
    }

    /// Human-readable backend name (kept for diagnostics / bench output).
    pub fn backend_name(&self) -> &'static str {
        "write(2)"
    }
}

impl Drop for SyscallFileWriter {
    fn drop(&mut self) {
        let _ = self.flush();
        let _ = self.file.set_len(self.high_water_mark as u64);
    }
}

impl io::Write for SyscallFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        SyscallFileWriter::write(self, buf).map_err(io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        SyscallFileWriter::flush(self).map_err(io::Error::other)
    }
}

impl io::Seek for SyscallFileWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        SyscallFileWriter::seek(self, pos).map_err(io::Error::other)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position())
    }
}

// ============================================================================
// MmapRingWriter — mmap-based ring buffer writer for fixed-size regions
// ============================================================================

/// Memory-mapped ring buffer writer for fixed-size file regions.
///
/// Optimized for the ring buffer write pattern: sequential slot writes
/// within a fixed-size region that wraps around. Uses MAP_SHARED mmap
/// so writes go directly to the page cache with zero system calls.
///
/// ## Why mmap is ideal for ring buffers
///
/// - **Zero syscall writes**: `write_at` is a pure `memcpy` (~10ns)
/// - **Zero syscall reads**: `read_at` reads directly from mapped memory
/// - **No buffering complexity**: no flush/seek/position tracking needed
/// - **No ring-wrap overhead**: random access within the mapped region
/// - **Kernel handles writeback**: dirty pages are written back asynchronously
pub struct MmapRingWriter {
    /// Logical start pointer for the ring buffer region
    ptr: *mut u8,
    /// Total size of the logical region in bytes
    len: usize,
    /// Owns the aligned mapping backing the logical region
    mapping: FileMapping,
    /// File descriptor (kept open for the lifetime of the mapping)
    _file: File,
}

impl MmapRingWriter {
    /// Create a new MmapRingWriter by memory-mapping a region of an existing file.
    ///
    /// # Arguments
    /// * `path` - Path to the file to map
    /// * `offset` - Byte offset within the file where the ring buffer starts
    /// * `size` - Size of the ring buffer region in bytes
    pub fn open(path: &Path, offset: u64, size: u64) -> Result<Self> {
        if size == 0 {
            anyhow::bail!("cannot mmap zero-size ring buffer region");
        }

        let file = File::options()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("failed to open file for mmap ring writer: {:?}", path))?;

        let mapping =
            FileMapping::new(file.as_raw_fd(), offset, size, true).with_context(|| {
                format!(
                    "mmap failed for ring buffer at offset={}, size={}",
                    offset, size
                )
            })?;

        Ok(Self {
            ptr: mapping.as_mut_ptr(),
            len: mapping.len(),
            mapping,
            _file: file,
        })
    }

    /// Write a slot at the given byte offset within the ring buffer.
    ///
    /// Pure memcpy — no system calls. The kernel will asynchronously
    /// write dirty pages back to the file.
    #[inline]
    pub fn write_at(&self, offset: usize, data: &[u8]) {
        assert!(
            offset
                .checked_add(data.len())
                .is_some_and(|end| end <= self.len),
            "write_at out of bounds: offset={}, len={}, region_len={}",
            offset,
            data.len(),
            self.len
        );
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(offset), data.len());
        }
    }

    /// Read a slot at the given byte offset within the ring buffer.
    ///
    /// Pure memcpy — no system calls.
    #[inline]
    pub fn read_at(&self, offset: usize, buf: &mut [u8]) {
        assert!(
            offset
                .checked_add(buf.len())
                .is_some_and(|end| end <= self.len),
            "read_at out of bounds: offset={}, len={}, region_len={}",
            offset,
            buf.len(),
            self.len
        );
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.ptr.add(offset) as *const u8,
                buf.as_mut_ptr(),
                buf.len(),
            );
        }
    }

    /// Get the mapped region size.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Sync dirty pages to disk asynchronously (MS_ASYNC).
    ///
    /// This is optional — the kernel will write back dirty pages on its own.
    /// Call this if you want to hint the kernel to start writeback sooner.
    pub fn sync_async(&self) -> Result<()> {
        self.mapping
            .sync(libc::MS_ASYNC)
            .context("msync(MS_ASYNC) failed")
    }

    /// Sync dirty pages to disk synchronously (MS_SYNC).
    pub fn sync(&self) -> Result<()> {
        self.mapping
            .sync(libc::MS_SYNC)
            .context("msync(MS_SYNC) failed")
    }

    /// Advise the kernel that the specified byte range is no longer needed.
    ///
    /// For `MAP_SHARED` file-backed mappings, `MADV_DONTNEED` drops the
    /// process's page-table entries for the range, releasing RSS. The
    /// underlying file content is preserved (dirty pages are written back
    /// before being evicted). A subsequent access will re-fault the page
    /// from the page cache — a minor fault, not a disk read.
    ///
    /// Only complete runtime-sized pages contained in the logical range are
    /// advised. Returns `false` when the range contains no complete page.
    ///
    /// # Errors
    ///
    /// Returns `ErrorKind::InvalidInput` if the range overflows or exceeds
    /// the logical region. Returns the raw `madvise(2)` errno on failure.
    pub fn madvise_dontneed(&self, offset: usize, len: usize) -> io::Result<bool> {
        self.mapping.advise_range(offset, len, libc::MADV_DONTNEED)
    }

    /// Release every complete system page of the region.
    /// Returns the number of bytes released.
    pub fn madvise_dontneed_all(&self) -> io::Result<usize> {
        self.mapping.advise_all(libc::MADV_DONTNEED)
    }

    /// Get the raw pointer to the mapped region (for atomic header access).
    #[inline]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr as *const u8
    }

    /// Get the raw mutable pointer to the mapped region.
    #[inline]
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.ptr
    }

    /// Get a human-readable backend name.
    pub fn backend_name(&self) -> &'static str {
        "mmap"
    }
}

// Safety: MmapRingWriter is safe to send between threads.
// The mmap region is MAP_SHARED and we only access it from the owning thread.
unsafe impl Send for MmapRingWriter {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// Helper: create a temp file of the given size and return its path.
    fn create_temp_file(size: usize) -> (tempfile::NamedTempFile, std::path::PathBuf) {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(&vec![0u8; size]).unwrap();
        f.flush().unwrap();
        let path = f.path().to_path_buf();
        (f, path)
    }

    fn page_size() -> usize {
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(size > 0);
        size as usize
    }

    #[test]
    fn test_unaligned_mapping_preserves_sentinels_and_syncs() {
        let page = page_size();
        let offset = page + 37;
        let size = 2 * page + 19;
        let file_size = offset + size + page;
        let (f, path) = create_temp_file(file_size);
        f.as_file().write_all_at(&vec![0xa5; file_size], 0).unwrap();
        let data = vec![0x3c; size];
        {
            let w = MmapRingWriter::open(&path, offset as u64, size as u64).unwrap();
            assert_eq!(w.len(), size);
            assert_eq!(w.as_ptr() as usize % page, offset % page);
            w.write_at(0, &data);
            w.sync_async().unwrap();
            w.sync().unwrap();
            assert!(w.madvise_dontneed(0, size).unwrap());
            let mut actual = vec![0; size];
            w.read_at(0, &mut actual);
            assert_eq!(actual, data);
        }
        let actual = std::fs::read(path).unwrap();
        assert_eq!(actual.len(), file_size);
        assert!(actual[..offset].iter().all(|&byte| byte == 0xa5));
        assert_eq!(&actual[offset..offset + size], data.as_slice());
        assert!(actual[offset + size..].iter().all(|&byte| byte == 0xa5));
    }

    #[test]
    fn test_open_rejects_short_file_and_invalid_ranges() {
        let size = page_size();
        let (_f, path) = create_temp_file(size);
        for (offset, len) in [(1, size as u64), (size as u64, 1), (u64::MAX, 2), (0, 0)] {
            assert!(MmapRingWriter::open(&path, offset, len).is_err());
        }
    }

    #[test]
    fn test_safe_access_rejects_out_of_bounds_and_overflow() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let size = page_size();
        let (_f, path) = create_temp_file(size);
        let w = MmapRingWriter::open(&path, 0, size as u64).unwrap();
        for (offset, len) in [(size, 1), (usize::MAX, 1), (size + 1, 0)] {
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    w.write_at(offset, &vec![0; len]);
                }))
                .is_err()
            );
            assert!(
                catch_unwind(AssertUnwindSafe(|| {
                    w.read_at(offset, &mut vec![0; len]);
                }))
                .is_err()
            );
        }
        w.write_at(size, &[]);
        w.read_at(size, &mut []);
    }

    #[test]
    fn test_madvise_dontneed_rounds_unaligned_range_inward() {
        let page = page_size();
        let size = 3 * page;
        let (_f, path) = create_temp_file(size);
        let w = MmapRingWriter::open(&path, 0, size as u64).unwrap();
        assert!(w.madvise_dontneed(1, 2 * page).unwrap());
        assert!(w.madvise_dontneed(0, page + 1).unwrap());
        assert!(!w.madvise_dontneed(1, page).unwrap());
        assert!(!w.madvise_dontneed(0, page - 1).unwrap());
    }

    #[test]
    fn test_madvise_dontneed_uses_absolute_page_boundaries() {
        let page = page_size();
        let (_f, path) = create_temp_file(3 * page);
        let w = MmapRingWriter::open(&path, 1, (2 * page) as u64).unwrap();
        assert!(!w.madvise_dontneed(0, page).unwrap());
        assert!(w.madvise_dontneed(page - 1, page).unwrap());
        assert!(!w.madvise_dontneed(2 * page - 1, 1).unwrap());
    }

    #[test]
    fn test_madvise_dontneed_rejects_out_of_bounds() {
        let page = page_size();
        let size = 2 * page;
        let (_f, path) = create_temp_file(size);
        let w = MmapRingWriter::open(&path, 0, size as u64).unwrap();
        for (offset, len) in [(page, size), (usize::MAX, 1), (size + 1, 0)] {
            let err = w.madvise_dontneed(offset, len).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn test_madvise_dontneed_ok_on_aligned() {
        let page = page_size();
        let size = 2 * page;
        let (_f, path) = create_temp_file(size);
        let w = MmapRingWriter::open(&path, 0, size as u64).unwrap();
        assert!(w.madvise_dontneed(0, page).unwrap());
        assert!(w.madvise_dontneed(page, page).unwrap());
    }

    #[test]
    fn test_madvise_dontneed_zero_len_is_noop() {
        let size = page_size();
        let (_f, path) = create_temp_file(size);
        let w = MmapRingWriter::open(&path, 0, size as u64).unwrap();
        for offset in [0, 1, size] {
            assert!(!w.madvise_dontneed(offset, 0).unwrap());
        }
    }

    /// The whole-mapping release covers complete system pages only and keeps
    /// the data; an unaligned view releases only its inner pages.
    #[test]
    fn test_madvise_dontneed_all_releases_aligned_prefix() {
        let page = page_size();
        let size = 3 * page + 100;
        let (_f, path) = create_temp_file(size + page);
        let w = MmapRingWriter::open(&path, 0, size as u64).unwrap();
        w.write_at(page, b"kept");

        assert_eq!(w.madvise_dontneed_all().unwrap(), 3 * page);

        let mut buf = [0u8; 4];
        w.read_at(page, &mut buf);
        assert_eq!(&buf, b"kept", "MAP_SHARED data must survive DONTNEED");

        let unaligned = MmapRingWriter::open(&path, 1, (page + 1) as u64).unwrap();
        assert_eq!(unaligned.madvise_dontneed_all().unwrap(), 0);
        let inner = MmapRingWriter::open(&path, 1, (2 * page) as u64).unwrap();
        assert_eq!(inner.madvise_dontneed_all().unwrap(), page);
    }
}
