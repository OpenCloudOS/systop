// Zero-copy file reading utilities
//
// Provides high-performance file readers optimized for procfs/sysfs:
// - Stack-buffer reader for small files (<256 bytes)
// - Heap-buffer reader for medium files (<64KB)
// - File descriptor caching to avoid repeated open/close
// - Fast integer parsing without allocation

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;

/// Fast u64 parsing without allocations; delegates to the byte-slice parser.
#[inline]
pub fn parse_u64_fast(s: &str) -> u64 {
    parse_u64_from_bytes(s.as_bytes())
}

/// Fast u64 parsing from raw byte slice.
#[inline]
pub fn parse_u64_from_bytes(bytes: &[u8]) -> u64 {
    let mut result: u64 = 0;
    for &b in bytes {
        if b.is_ascii_digit() {
            result = result.wrapping_mul(10).wrapping_add((b - b'0') as u64);
        } else if b == b'\n' || b == b' ' || b == b'\t' {
            break;
        }
    }
    result
}

/// Fast i64 parsing from raw byte slice (handles negative values).
#[inline]
pub fn parse_i64_from_bytes(bytes: &[u8]) -> i64 {
    let mut result: i64 = 0;
    let mut negative = false;
    let mut started = false;

    for &b in bytes {
        if b == b'-' && !started {
            negative = true;
            started = true;
        } else if b.is_ascii_digit() {
            result = result.wrapping_mul(10).wrapping_add((b - b'0') as i64);
            started = true;
        } else if started {
            break;
        }
    }

    if negative { -result } else { result }
}

/// Zero-copy file reader using stack buffer.
///
/// Optimized for reading small sysfs/procfs files (< 256 bytes)
/// without heap allocation. Uses a stack-allocated buffer.
pub struct ZeroCopyReader {
    buffer: [u8; 256],
}

impl ZeroCopyReader {
    pub fn new() -> Self {
        Self { buffer: [0u8; 256] }
    }

    /// Read file content into internal buffer.
    /// Returns a string slice view of the data.
    #[inline]
    pub fn read_file(&mut self, path: &str) -> io::Result<&str> {
        let mut file = File::open(path)?;
        let n = file.read(&mut self.buffer)?;
        // Safe: procfs/sysfs files are always valid UTF-8
        Ok(unsafe { std::str::from_utf8_unchecked(&self.buffer[..n]) })
    }

    /// Read and parse file as u64 directly (most common case for sysfs).
    #[inline]
    pub fn read_u64(&mut self, path: &str) -> io::Result<u64> {
        let content = self.read_file(path)?;
        Ok(parse_u64_fast(content))
    }

    /// Read file content as raw bytes.
    #[inline]
    pub fn read_bytes(&mut self, path: &str) -> io::Result<&[u8]> {
        let mut file = File::open(path)?;
        let n = file.read(&mut self.buffer)?;
        Ok(&self.buffer[..n])
    }
}

impl Default for ZeroCopyReader {
    fn default() -> Self {
        Self::new()
    }
}

/// Heap-buffer reader for medium-sized files.
///
/// Uses a pre-allocated heap buffer that is reused across reads
/// to avoid repeated allocation. Suitable for files like
/// /proc/stat, /proc/meminfo (typically 1-10 KB).
pub struct HeapBufferReader {
    buffer: Vec<u8>,
}

impl HeapBufferReader {
    /// Create a new reader with the given initial buffer capacity.
    pub fn new(capacity: usize) -> Self {
        Self {
            buffer: vec![0u8; capacity],
        }
    }

    /// Read a file using pread (read from offset 0 without seeking).
    ///
    /// Returns a byte slice of the data read. The internal buffer
    /// is reused across calls.
    #[inline]
    pub fn pread_file(&mut self, path: &str) -> io::Result<&[u8]> {
        let file = File::open(path)?;
        let fd = file.as_raw_fd();
        let n = unsafe {
            libc::pread(
                fd,
                self.buffer.as_mut_ptr() as *mut libc::c_void,
                self.buffer.len(),
                0,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(&self.buffer[..n as usize])
    }

    /// Read a file and return as string slice.
    #[inline]
    pub fn pread_file_str(&mut self, path: &str) -> io::Result<&str> {
        let bytes = self.pread_file(path)?;
        Ok(unsafe { std::str::from_utf8_unchecked(bytes) })
    }

    /// Read a file entirely (may need to read multiple times for large files).
    #[inline]
    pub fn read_file(&mut self, path: &str) -> io::Result<&[u8]> {
        let mut file = File::open(path)?;
        let mut total = 0;
        loop {
            if total >= self.buffer.len() {
                // Grow buffer if needed
                self.buffer.resize(self.buffer.len() * 2, 0);
            }
            let n = file.read(&mut self.buffer[total..])?;
            if n == 0 {
                break;
            }
            total += n;
        }
        Ok(&self.buffer[..total])
    }

    /// Read a file and return as string.
    #[inline]
    pub fn read_file_str(&mut self, path: &str) -> io::Result<&str> {
        let bytes = self.read_file(path)?;
        Ok(unsafe { std::str::from_utf8_unchecked(bytes) })
    }

    /// Current buffer capacity.
    pub fn capacity(&self) -> usize {
        self.buffer.len()
    }

    /// Double the buffer after a caller detected a truncated pread.
    pub fn grow(&mut self) {
        self.buffer.resize(self.buffer.len() * 2, 0);
    }
}

impl Default for HeapBufferReader {
    fn default() -> Self {
        Self::new(8192)
    }
}

/// Cached file descriptor for repeated reads of the same file.
///
/// Opens the file once and uses pread() for subsequent reads,
/// avoiding the overhead of open/close on each collection cycle.
pub struct CachedFdReader {
    fd: RawFd,
    buffer: Vec<u8>,
    // We keep the File to ensure it's closed on drop
    _file: File,
}

impl CachedFdReader {
    /// Open a file and cache its file descriptor.
    pub fn open(path: &str, buffer_size: usize) -> io::Result<Self> {
        let file = File::open(path)?;
        let fd = file.as_raw_fd();
        Ok(Self {
            fd,
            buffer: vec![0u8; buffer_size],
            _file: file,
        })
    }

    /// Open a file and cache its file descriptor.
    pub fn open_path(path: &Path, buffer_size: usize) -> io::Result<Self> {
        let file = File::open(path)?;
        let fd = file.as_raw_fd();
        Ok(Self {
            fd,
            buffer: vec![0u8; buffer_size],
            _file: file,
        })
    }

    /// Read from the cached file descriptor using pread (from offset 0).
    #[inline]
    pub fn read(&mut self) -> io::Result<&[u8]> {
        let n = unsafe {
            libc::pread(
                self.fd,
                self.buffer.as_mut_ptr() as *mut libc::c_void,
                self.buffer.len(),
                0,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(&self.buffer[..n as usize])
    }

    /// Read from cached fd and return as string.
    #[inline]
    pub fn read_str(&mut self) -> io::Result<&str> {
        let bytes = self.read()?;
        Ok(unsafe { std::str::from_utf8_unchecked(bytes) })
    }
}

/// Batch file reader with path caching.
///
/// Reads multiple small files efficiently using a shared ZeroCopyReader.
pub struct BatchFileReader {
    pub reader: ZeroCopyReader,
}

impl BatchFileReader {
    pub fn new() -> Self {
        Self {
            reader: ZeroCopyReader::new(),
        }
    }

    /// Read multiple files and return (filename, value) pairs.
    pub fn read_files(&mut self, paths: &[String]) -> Vec<(String, u64)> {
        let mut results = Vec::with_capacity(paths.len());

        for path in paths {
            if let Ok(value) = self.reader.read_u64(path)
                && let Some(filename) = Path::new(path).file_name()
            {
                results.push((filename.to_string_lossy().to_string(), value));
            }
        }

        results
    }

    /// Clear any cached state.
    #[inline]
    pub fn clear_cache(&mut self) {
        // Currently no-op, allows for future fd caching
    }
}

impl Default for BatchFileReader {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// ProcDirScanner — High-performance /proc directory scanner using getdents64
// ============================================================================

/// Offsets inside a `linux_dirent64` header: `u64 d_ino`, `i64 d_off`,
/// `u16 d_reclen`, `u8 d_type`, then the NUL-terminated `d_name`.
const DIRENT_RECLEN_OFFSET: usize = 16;
const DIRENT_TYPE_OFFSET: usize = 18;
const DIRENT_NAME_OFFSET: usize = 19;

/// Walk the records in a `getdents64` buffer without copying it.
///
/// Yields `(d_name, d_type)` for each record. A zero `d_reclen` ends the walk,
/// matching the hand-rolled loops this helper replaces. The caller must pass a
/// buffer whose first `nread` bytes were filled by `SYS_getdents64`, so every
/// record contains the 19-byte header and a NUL-terminated name.
///
/// Header fields are read byte-by-byte: the kernel writes into plain byte
/// buffers that are only guaranteed 1-byte alignment, so casting the record
/// pointer to a struct with `u64` fields would be undefined behaviour.
pub(crate) fn dirents(buf: &[u8], nread: usize) -> impl Iterator<Item = (*const u8, u8)> + '_ {
    let mut offset = 0usize;
    std::iter::from_fn(move || {
        if offset + DIRENT_NAME_OFFSET > nread {
            return None;
        }
        let reclen = u16::from_ne_bytes([
            buf[offset + DIRENT_RECLEN_OFFSET],
            buf[offset + DIRENT_RECLEN_OFFSET + 1],
        ]) as usize;
        if reclen == 0 {
            return None;
        }
        let d_type = buf[offset + DIRENT_TYPE_OFFSET];
        let name_ptr = buf[offset + DIRENT_NAME_OFFSET..].as_ptr();
        offset += reclen;
        Some((name_ptr, d_type))
    })
}

/// High-performance /proc directory scanner using raw getdents64 syscall.
///
/// Advantages over std::fs::read_dir():
/// - Single syscall returns many entries at once (vs one-at-a-time iteration)
/// - No heap allocation per entry
/// - Optionally uses openat() with a cached /proc fd to avoid path lookup
pub struct ProcDirScanner {
    /// Cached fd for /proc directory (or -1 if not cached)
    proc_fd: i32,
    /// Buffer for getdents64 results
    buf: Vec<u8>,
}

impl ProcDirScanner {
    /// Create a new scanner with a cached /proc fd for use with openat().
    pub fn new() -> Self {
        let proc_fd = unsafe { libc::open(c"/proc".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        Self {
            proc_fd,
            buf: vec![0u8; 8192],
        }
    }

    /// Scan /proc for numeric PID directories.
    /// Returns a Vec of PIDs found.
    pub fn scan_pids(&mut self) -> Vec<u32> {
        let mut pids = Vec::with_capacity(512);

        // Open /proc fresh each time (directory fd position is stateful)
        let dir_fd = unsafe { libc::open(c"/proc".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
        if dir_fd < 0 {
            return pids;
        }

        loop {
            let nread = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    dir_fd,
                    self.buf.as_mut_ptr() as *mut libc::c_void,
                    self.buf.len(),
                )
            };
            if nread <= 0 {
                break;
            }

            for (name_ptr, d_type) in dirents(&self.buf, nread as usize) {
                // Only process directories (d_type == DT_DIR == 4)
                if d_type != 4 {
                    continue;
                }
                let Some(pid) = parse_numeric_cstr(name_ptr) else {
                    continue;
                };
                pids.push(pid);
            }
        }

        unsafe {
            libc::close(dir_fd);
        }
        pids
    }

    /// Open a file under /proc/{pid}/... using openat() with the cached /proc fd.
    /// Returns an fd that must be closed by the caller, or -1 on error.
    #[inline]
    pub fn openat_proc(&self, relative_path: &[u8]) -> i32 {
        if self.proc_fd < 0 {
            return -1;
        }
        unsafe {
            libc::openat(
                self.proc_fd,
                relative_path.as_ptr() as *const _,
                libc::O_RDONLY,
            )
        }
    }

    /// Read a file under /proc using openat + pread, writing into the provided buffer.
    /// Returns the number of bytes read, or an error.
    /// `relative_path` must be null-terminated.
    #[inline]
    pub fn pread_relative(&self, relative_path: &[u8], buf: &mut [u8]) -> std::io::Result<usize> {
        let fd = self.openat_proc(relative_path);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        unsafe {
            libc::close(fd);
        }
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    /// Read a file under /proc using openat + pread, returning a string slice.
    /// `relative_path` must be null-terminated.
    #[inline]
    pub fn pread_relative_str<'a>(
        &self,
        relative_path: &[u8],
        buf: &'a mut [u8],
    ) -> std::io::Result<&'a str> {
        let n = self.pread_relative(relative_path, buf)?;
        Ok(unsafe { std::str::from_utf8_unchecked(&buf[..n]) })
    }
}

impl Default for ProcDirScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ProcDirScanner {
    fn drop(&mut self) {
        if self.proc_fd >= 0 {
            unsafe {
                libc::close(self.proc_fd);
            }
        }
    }
}

/// Parse a numeric PID/TID from a null-terminated C string pointer.
/// Returns None if the string is empty or contains non-digit characters.
#[inline]
pub(crate) fn parse_numeric_cstr(ptr: *const u8) -> Option<u32> {
    let mut result: u32 = 0;
    let mut i = 0;
    loop {
        // SAFETY: ptr points at a NUL-terminated d_name inside a getdents64
        // record; the loop stops at the first NUL byte.
        let b = unsafe { *ptr.add(i) };
        if b == 0 {
            break;
        }
        if !b.is_ascii_digit() {
            return None;
        }
        result = result.wrapping_mul(10).wrapping_add((b - b'0') as u32);
        i += 1;
    }
    if i == 0 { None } else { Some(result) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirents_walks_records_and_stops_at_zero_reclen() {
        // Deliberately start at an odd address: getdents buffers are byte slices.
        let mut raw = [0u8; 73];
        let buf = &mut raw[1..];
        buf[16..18].copy_from_slice(&24u16.to_ne_bytes());
        buf[18] = 4;
        buf[19..23].copy_from_slice(b"123\0");
        buf[40..42].copy_from_slice(&24u16.to_ne_bytes());
        buf[42] = 4;
        buf[43..47].copy_from_slice(b"456\0");

        let names: Vec<u32> = dirents(buf, 48)
            .filter(|(_, kind)| *kind == 4)
            .filter_map(|(name, _)| parse_numeric_cstr(name))
            .collect();
        assert_eq!(names, vec![123, 456]);

        buf[40..42].copy_from_slice(&0u16.to_ne_bytes());
        let stopped: Vec<u32> = dirents(buf, 72)
            .filter(|(_, kind)| *kind == 4)
            .filter_map(|(name, _)| parse_numeric_cstr(name))
            .collect();
        assert_eq!(stopped, vec![123]);
    }

    #[test]
    fn numeric_cstr_accepts_digits_and_rejects_noise() {
        assert_eq!(parse_numeric_cstr(c"123".as_ptr().cast::<u8>()), Some(123));
        assert_eq!(parse_numeric_cstr(c"".as_ptr().cast::<u8>()), None);
        assert_eq!(parse_numeric_cstr(c"12x".as_ptr().cast::<u8>()), None);
        assert_eq!(
            parse_numeric_cstr(c"4294967296".as_ptr().cast::<u8>()),
            Some(0)
        );
    }

    #[test]
    fn test_parse_u64_fast() {
        assert_eq!(parse_u64_fast("12345"), 12345);
        assert_eq!(parse_u64_fast("12345\n"), 12345);
        assert_eq!(parse_u64_fast("0"), 0);
        assert_eq!(parse_u64_fast("  "), 0);
        assert_eq!(parse_u64_fast("42 rest"), 42);
    }

    #[test]
    fn test_parse_u64_from_bytes() {
        assert_eq!(parse_u64_from_bytes(b"12345"), 12345);
        assert_eq!(parse_u64_from_bytes(b"12345\n"), 12345);
        assert_eq!(parse_u64_from_bytes(b"0"), 0);
    }

    #[test]
    fn test_parse_i64_from_bytes() {
        assert_eq!(parse_i64_from_bytes(b"12345"), 12345);
        assert_eq!(parse_i64_from_bytes(b"-12345"), -12345);
        assert_eq!(parse_i64_from_bytes(b"0"), 0);
    }

    #[test]
    fn test_heap_buffer_reader_default() {
        let reader = HeapBufferReader::default();
        assert_eq!(reader.capacity(), 8192);
    }
}
