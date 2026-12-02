use std::io;
use std::os::fd::RawFd;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(crate) fn page_size() -> io::Result<usize> {
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let size = usize::try_from(size).map_err(|_| invalid("invalid system page size"))?;
    if !size.is_power_of_two() {
        return Err(invalid("invalid system page size"));
    }
    Ok(size)
}

#[derive(Debug)]
struct Layout {
    offset: libc::off_t,
    delta: usize,
    len: usize,
    mapped_len: usize,
}

impl Layout {
    fn new(offset: u64, size: u64, page: usize) -> io::Result<Self> {
        if !page.is_power_of_two() || size == 0 {
            return Err(invalid("invalid mapping size or page size"));
        }
        let end = offset
            .checked_add(size)
            .ok_or_else(|| invalid("mapping range overflow"))?;
        libc::off_t::try_from(end).map_err(|_| invalid("mapping exceeds off_t range"))?;
        let aligned = offset & !((page as u64) - 1);
        let delta =
            usize::try_from(offset - aligned).map_err(|_| invalid("mapping delta overflow"))?;
        let len =
            usize::try_from(size).map_err(|_| invalid("mapping size exceeds address space"))?;
        let mapped_len = delta
            .checked_add(len)
            .and_then(|n| n.checked_add(page - 1))
            .map(|n| n & !(page - 1))
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(|| invalid("mapping length overflow"))?;
        Ok(Self {
            offset: aligned as libc::off_t,
            delta,
            len,
            mapped_len,
        })
    }
}

fn check_file_range(fd: RawFd, offset: u64, size: u64) -> io::Result<()> {
    let end = offset
        .checked_add(size)
        .ok_or_else(|| invalid("mapping range overflow"))?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    if stat.st_size < 0 || end > stat.st_size as u64 {
        return Err(invalid("mapping range exceeds backing file"));
    }
    Ok(())
}

fn full_pages(
    delta: usize,
    view_len: usize,
    offset: usize,
    len: usize,
    page: usize,
) -> io::Result<Option<(usize, usize)>> {
    let end = offset
        .checked_add(len)
        .filter(|&end| end <= view_len)
        .ok_or_else(|| invalid("advice range exceeds mapped view"))?;
    let start = delta
        .checked_add(offset)
        .and_then(|n| n.checked_add(page - 1))
        .map(|n| n & !(page - 1))
        .ok_or_else(|| invalid("advice range overflow"))?;
    let end = delta
        .checked_add(end)
        .ok_or_else(|| invalid("advice range overflow"))?
        & !(page - 1);
    Ok((end > start).then(|| (start, end - start)))
}

/// Owns a page-aligned mapping and exposes only the requested file region.
/// The backing file must not be truncated while the mapping is in use.
pub struct FileMapping {
    base: *mut u8,
    mapped_len: usize,
    ptr: *mut u8,
    len: usize,
    offset: u64,
    writable: bool,
    page: usize,
}

// SAFETY: Access to mapped bytes is through raw pointers or unsafe slices;
// callers must provide synchronization and uphold the access contracts.
unsafe impl Send for FileMapping {}
unsafe impl Sync for FileMapping {}

impl FileMapping {
    pub fn new(fd: RawFd, offset: u64, size: u64, writable: bool) -> io::Result<Self> {
        let page = page_size()?;
        let layout = Layout::new(offset, size, page)?;
        check_file_range(fd, offset, size)?;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                layout.mapped_len,
                if writable {
                    libc::PROT_READ | libc::PROT_WRITE
                } else {
                    libc::PROT_READ
                },
                if writable {
                    libc::MAP_SHARED
                } else {
                    libc::MAP_PRIVATE
                },
                fd,
                layout.offset,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let base = base.cast::<u8>();
        // File mappings are durable on-disk caches; keep them out of core dumps.
        super::util::exclude_from_core_dump(base, layout.mapped_len, "file mapping");
        Ok(Self {
            base,
            mapped_len: layout.mapped_len,
            ptr: unsafe { base.add(layout.delta) },
            len: layout.len,
            offset,
            writable,
            page,
        })
    }

    /// Take ownership of an existing mapping with no logical prefix.
    ///
    /// # Safety
    /// `ptr` must be a successful mmap result for `len > 0` bytes and must
    /// not be unmapped separately. The mapping must be readable and writable.
    pub unsafe fn from_raw_parts(ptr: *mut u8, len: usize) -> Self {
        Self {
            base: ptr,
            mapped_len: len,
            ptr,
            len,
            offset: 0,
            writable: true,
            page: page_size().expect("system page size unavailable"),
        }
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.ptr
    }
    pub fn len(&self) -> usize {
        self.len
    }

    /// # Safety
    /// The caller must prevent concurrent writes for the lifetime of the slice.
    pub unsafe fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// # Safety
    /// The mapping must be writable, and the caller must ensure exclusive
    /// access to these bytes for the lifetime of the returned slice.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn as_mut_slice(&self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    pub fn sync(&self, flags: i32) -> io::Result<()> {
        if unsafe { libc::msync(self.base.cast(), self.mapped_len, flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Advise only complete system pages contained in the logical range.
    /// Returns false when no complete page can be advised without touching
    /// adjacent data. The caller must retire the range before DONTNEED.
    pub fn advise_range(&self, offset: usize, len: usize, advice: i32) -> io::Result<bool> {
        let delta = (self.ptr as usize) - (self.base as usize);
        let Some((start, len)) = full_pages(delta, self.len, offset, len, self.page)? else {
            return Ok(false);
        };
        if unsafe { libc::madvise(self.base.add(start).cast(), len, advice) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(true)
    }

    /// Advise every complete system page inside the logical view.
    /// Returns the number of bytes advised (0 when no complete page exists).
    pub fn advise_all(&self, advice: i32) -> io::Result<usize> {
        let delta = (self.ptr as usize) - (self.base as usize);
        let Some((start, len)) = full_pages(delta, self.len, 0, self.len, self.page)? else {
            return Ok(0);
        };
        if unsafe { libc::madvise(self.base.add(start).cast(), len, advice) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(len)
    }

    /// Grow a file mapping after its backing file has been extended.
    /// Failure preserves the original mapping and its logical view.
    pub fn resize(&mut self, fd: RawFd, size: u64) -> io::Result<()> {
        self.resize_with(fd, size, |base, old_len, new_len| unsafe {
            libc::mremap(base, old_len, new_len, libc::MREMAP_MAYMOVE)
        })
    }

    fn resize_with(
        &mut self,
        fd: RawFd,
        size: u64,
        remap: impl FnOnce(*mut libc::c_void, usize, usize) -> *mut libc::c_void,
    ) -> io::Result<()> {
        let layout = Layout::new(self.offset, size, self.page)?;
        check_file_range(fd, self.offset, size)?;
        if layout.len < self.len {
            return Err(invalid("mapping resize cannot shrink"));
        }
        if layout.mapped_len != self.mapped_len {
            let base = remap(self.base.cast(), self.mapped_len, layout.mapped_len);
            if base == libc::MAP_FAILED {
                let replacement = Self::new(fd, self.offset, size, self.writable)?;
                *self = replacement;
                return Ok(());
            }
            self.base = base.cast();
            self.mapped_len = layout.mapped_len;
            super::util::exclude_from_core_dump(
                self.base,
                self.mapped_len,
                "file mapping (mremap)",
            );
        }
        self.ptr = unsafe { self.base.add(layout.delta) };
        self.len = layout.len;
        Ok(())
    }
}

impl Drop for FileMapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base.cast(), self.mapped_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;

    #[test]
    fn layout_preserves_4k_file_offsets_on_both_page_sizes() {
        for page in [4096, 65536] {
            let layout = Layout::new(16_797_696, 71_123, page).unwrap();
            assert_eq!(layout.offset as u64 + layout.delta as u64, 16_797_696);
            assert_eq!(layout.offset as usize % page, 0);
            assert_eq!(layout.mapped_len % page, 0);
            assert_eq!(layout.len, 71_123);
            assert!(layout.delta + layout.len <= layout.mapped_len);
            if page == 65536 {
                assert_eq!(layout.offset, 16_777_216);
                assert_eq!(layout.delta, 20_480);
            }
        }
    }

    #[test]
    fn layout_rejects_invalid_and_overflowing_ranges() {
        for (offset, size, page) in [
            (0, 0, 4096),
            (0, 1, 0),
            (0, 1, 123),
            (u64::MAX, 2, 65536),
            (0, u64::MAX, 65536),
            (0, isize::MAX as u64, 65536),
        ] {
            assert!(Layout::new(offset, size, page).is_err());
        }
    }

    #[test]
    fn advice_excludes_partial_and_neighboring_pages() {
        for page in [4096, 65536] {
            assert_eq!(
                full_pages(17, page * 3, 0, page * 3, page).unwrap(),
                Some((page, page * 2))
            );
            assert_eq!(full_pages(17, page, 0, page, page).unwrap(), None);
            assert_eq!(
                full_pages(0, page * 3, page, page, page).unwrap(),
                Some((page, page))
            );
            assert!(full_pages(17, page, page, 1, page).is_err());
            assert!(full_pages(17, page, usize::MAX, 2, page).is_err());
        }
    }

    #[test]
    fn unaligned_mapping_sync_resize_and_readonly_roundtrip() {
        let page = page_size().unwrap();
        let file = tempfile::tempfile().unwrap();
        let offset = 4096;
        let len = page * 2 + 23;
        file.set_len(offset + len as u64 + 1).unwrap();
        file.write_all_at(&[0x51], offset - 1).unwrap();
        file.write_all_at(&[0x52], offset + len as u64).unwrap();
        let mut map = FileMapping::new(file.as_raw_fd(), offset, len as u64, true).unwrap();
        assert_eq!(map.len(), len);
        unsafe {
            map.as_mut_slice().fill(0x63);
        }
        map.sync(libc::MS_SYNC).unwrap();
        assert!(map.advise_range(0, len, libc::MADV_DONTNEED).unwrap());
        let mut byte = [0];
        file.read_exact_at(&mut byte, offset - 1).unwrap();
        assert_eq!(byte, [0x51]);
        file.read_exact_at(&mut byte, offset + len as u64).unwrap();
        assert_eq!(byte, [0x52]);
        assert!(map.resize(file.as_raw_fd(), (len + page) as u64).is_err());
        assert_eq!(map.len(), len);
        assert_eq!(unsafe { map.as_slice()[len - 1] }, 0x63);
        let new_len = len + page * 2;
        file.set_len(offset + new_len as u64).unwrap();
        map.resize(file.as_raw_fd(), new_len as u64).unwrap();
        unsafe {
            map.as_mut_slice()[new_len - 1] = 0x74;
        }
        map.sync(libc::MS_SYNC).unwrap();
        drop(map);
        let readonly = FileMapping::new(file.as_raw_fd(), offset, new_len as u64, false).unwrap();
        assert_eq!(unsafe { readonly.as_slice()[0] }, 0x63);
        assert_eq!(unsafe { readonly.as_slice()[len - 1] }, 0x63);
        assert_eq!(unsafe { readonly.as_slice()[new_len - 1] }, 0x74);
        assert!(FileMapping::new(file.as_raw_fd(), offset, new_len as u64 + 1, false).is_err());
        assert_eq!(file.metadata().unwrap().len(), offset + new_len as u64);
    }

    #[test]
    fn mapping_at_regression_records_offset() {
        let file = tempfile::tempfile().unwrap();
        let offset = 16_797_696;
        file.set_len(offset + 128).unwrap();
        let map = FileMapping::new(file.as_raw_fd(), offset, 128, true).unwrap();
        unsafe {
            map.as_mut_slice().fill(0x29);
        }
        map.sync(libc::MS_SYNC).unwrap();
        drop(map);
        let mut bytes = [0; 128];
        file.read_exact_at(&mut bytes, offset).unwrap();
        assert_eq!(bytes, [0x29; 128]);
    }

    fn vma_is_dontdump(addr: usize) -> bool {
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut in_range = false;
        for line in smaps.lines() {
            if let Some((start, end)) = line
                .split_once(' ')
                .and_then(|(range, _)| range.split_once('-'))
                .and_then(|(s, e)| {
                    Some((
                        usize::from_str_radix(s, 16).ok()?,
                        usize::from_str_radix(e, 16).ok()?,
                    ))
                })
            {
                in_range = start <= addr && addr < end;
            }
            if in_range && line.starts_with("VmFlags:") {
                return line.split_whitespace().any(|flag| flag == "dd");
            }
        }
        false
    }

    #[test]
    fn mappings_are_excluded_from_core_dumps_and_release_whole_pages() {
        let page = page_size().unwrap();
        let file = tempfile::tempfile().unwrap();
        let offset = 4096u64;
        file.set_len(offset + 4 * page as u64).unwrap();
        let mut map = FileMapping::new(file.as_raw_fd(), offset, page as u64, true).unwrap();
        assert!(vma_is_dontdump(map.as_ptr() as usize));
        let expected = if (offset as usize).is_multiple_of(page) {
            page
        } else {
            0
        };
        assert_eq!(map.advise_all(libc::MADV_DONTNEED).unwrap(), expected);
        map.resize(file.as_raw_fd(), 3 * page as u64).unwrap();
        assert!(vma_is_dontdump(map.as_ptr() as usize));
        assert!(vma_is_dontdump(map.as_ptr() as usize + map.len() - 1));
        let readonly = FileMapping::new(file.as_raw_fd(), offset, page as u64, false).unwrap();
        assert!(vma_is_dontdump(readonly.as_ptr() as usize));
    }

    #[test]
    fn failed_remap_fallback_preserves_old_mapping_until_success() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let page = page_size().unwrap();
        let offset = 4096;
        let initial = page as u64;
        let grown = initial * 3;
        file.as_file().set_len(offset + grown).unwrap();
        let mut map = FileMapping::new(file.as_raw_fd(), offset, initial, true).unwrap();
        unsafe {
            map.as_mut_slice().fill(0x37);
        }
        let original = map.as_ptr();
        let readonly_fd = std::fs::File::open(file.path()).unwrap();
        let error = map
            .resize_with(readonly_fd.as_raw_fd(), grown, |_, _, _| libc::MAP_FAILED)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EACCES));
        assert_eq!(map.as_ptr(), original);
        assert_eq!(map.len(), initial as usize);
        assert_eq!(unsafe { map.as_slice()[initial as usize - 1] }, 0x37);
        map.resize_with(file.as_raw_fd(), grown, |_, _, _| libc::MAP_FAILED)
            .unwrap();
        assert_eq!(map.len(), grown as usize);
        assert_eq!(unsafe { map.as_slice()[0] }, 0x37);
        unsafe {
            map.as_mut_slice()[grown as usize - 1] = 0x48;
        }
        map.sync(libc::MS_SYNC).unwrap();
        let mut byte = [0];
        file.as_file()
            .read_exact_at(&mut byte, offset + grown - 1)
            .unwrap();
        assert_eq!(byte, [0x48]);
    }
}
