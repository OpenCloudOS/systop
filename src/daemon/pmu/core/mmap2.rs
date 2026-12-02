use std::sync::atomic::Ordering;

use super::super::allocator::{MetadataRingAllocator, TaskEventRegion};
use super::super::intern::{SharedFilenameDict, parse_filename_entry, serialize_filename_entry};
use super::callchain::DictThreadStats;
use super::pipeline::DiskSlotInfo;
use super::pmu_file::{DictThreadStatsBatch, HeaderStatsWriter};

/// Bounded ring buffer for MMAP filename metadata: stores variable-size
/// `FNAM` entries. The ring silently overwrites its oldest content on wrap;
/// readers detect overwritten slots via fingerprint mismatch.
pub(crate) struct MetadataDict {
    filename_region: TaskEventRegion,
    filename_ring: MetadataRingAllocator,
}

impl MetadataDict {
    pub(crate) fn new(
        filename_region: TaskEventRegion,
        filename_ring: MetadataRingAllocator,
    ) -> Self {
        Self {
            filename_region,
            filename_ring,
        }
    }

    /// Hand the filename ring back to the kernel after [`Self::rebuild_into`]
    /// walked it end to end.
    ///
    /// The ring is sized by `[pmu].metadata_filename_ring_mb` (64 MiB on the
    /// tuned hosts) but only holds a few hundred KiB, and its pages are clean
    /// file-backed data — dropping them costs nothing and later writes
    /// re-fault the page cache. Returns the number of bytes released.
    pub(crate) fn release_resident_pages(&self) -> std::io::Result<usize> {
        self.filename_region.madvise_dontneed_all()
    }

    pub(crate) fn filename_write_pos(&self) -> u64 {
        self.filename_ring.write_pos()
    }

    pub(crate) fn filename_used_bytes(&self) -> u64 {
        self.filename_ring.used_bytes()
    }

    pub(crate) fn filename_wrap_count(&self) -> u64 {
        self.filename_ring.wrap_count()
    }

    pub(crate) fn persist_filename(
        &mut self,
        filename_fp: u64,
        bytes: &[u8],
        stats: &DictThreadStats,
        batch: &mut DictThreadStatsBatch,
    ) -> Option<DiskSlotInfo> {
        let encoded = serialize_filename_entry(filename_fp, bytes);
        let entry_size = encoded.len();
        debug_assert!(entry_size.is_multiple_of(8));

        let Some(alloc) = self.filename_ring.allocate(entry_size) else {
            stats
                .metadata_filename_oversize_drops
                .fetch_add(1, Ordering::Relaxed);
            batch.metadata_filename_oversize_drops =
                batch.metadata_filename_oversize_drops.saturating_add(1);
            return None;
        };
        if alloc.wrapped {
            stats
                .metadata_filename_wraps
                .fetch_add(1, Ordering::Relaxed);
            batch.metadata_filename_wraps = batch.metadata_filename_wraps.saturating_add(1);
        }
        if !self.filename_region.try_write_at(alloc.offset, &encoded) {
            return None;
        }

        stats.mmap_filename_inserts.fetch_add(1, Ordering::Relaxed);
        stats
            .mmap_filename_bytes
            .fetch_add(entry_size as u64, Ordering::Relaxed);
        batch.mmap_filename_inserts += 1;
        Some(DiskSlotInfo {
            offset: alloc.offset,
            size: entry_size as u32,
        })
    }

    pub(crate) fn flush_region_used(&self, header: &HeaderStatsWriter) {
        header.store_metadata_filename_used_bytes(self.filename_ring.used_bytes());
        header.store_metadata_filename_write_pos(self.filename_ring.write_pos());
    }

    /// Scan the filename ring end-to-end, parse the entries that survived a possible
    /// wrap, and republish their offsets through the supplied intern dict.
    /// The supplied dict is cleared before the scan begins.
    pub(crate) fn rebuild_into(&self, filename_dict: &mut SharedFilenameDict) -> RebuildOutcome {
        filename_dict.clear();

        let filename_bytes = self
            .filename_region
            .as_bytes(self.filename_ring.region_size() as usize);
        Self::rebuild_from_bytes(filename_bytes, filename_dict)
    }

    /// Pure parser variant for unit tests.
    pub(crate) fn rebuild_from_bytes(
        filename_region_bytes: &[u8],
        filename_dict: &mut SharedFilenameDict,
    ) -> RebuildOutcome {
        let mut outcome = RebuildOutcome::default();

        let mut pos = 0usize;
        while pos + 16 <= filename_region_bytes.len() {
            match parse_filename_entry(&filename_region_bytes[pos..]) {
                Some((filename_fp, payload, total)) => {
                    filename_dict.force_record_primary(
                        filename_fp,
                        payload,
                        DiskSlotInfo {
                            offset: pos as u64,
                            size: total as u32,
                        },
                    );
                    outcome.filenames_recovered += 1;
                    pos += total;
                }
                None => {
                    pos += 8;
                }
            }
        }

        outcome
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RebuildOutcome {
    pub filenames_recovered: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;
    use std::sync::atomic::Ordering;

    use super::super::super::allocator::FILENAME_MAGIC;
    use super::super::super::intern::{InternOutcome, filename_fingerprint};

    fn new_fixture() -> (
        tempfile::NamedTempFile,
        MetadataDict,
        SharedFilenameDict,
        DictThreadStats,
        DictThreadStatsBatch,
    ) {
        let tf = tempfile::NamedTempFile::new().expect("tempfile");
        let fd = tf.as_file().as_raw_fd();
        let filename_size: u64 = 64 * 1024;
        unsafe {
            libc::ftruncate(fd, filename_size as libc::off_t);
        }
        let filename_region = TaskEventRegion::new(fd, 0, filename_size).unwrap();
        let filename_ring = MetadataRingAllocator::new(filename_size, 0);
        let dict = MetadataDict::new(filename_region, filename_ring);
        (
            tf,
            dict,
            SharedFilenameDict::new(),
            DictThreadStats::new(),
            DictThreadStatsBatch::new(),
        )
    }

    #[test]
    fn persist_filename_writes_fnam_entry_and_returns_offset() {
        let (tf, mut dict, mut filename_dict, stats, mut batch) = new_fixture();
        let filename = b"/bin/ls\0";
        let filename_fp = filename_fingerprint(filename);

        let slot = dict
            .persist_filename(filename_fp, filename, &stats, &mut batch)
            .expect("filename metadata should persist");
        filename_dict.record(filename_fp, filename, slot);

        let mut buf = vec![0u8; slot.size as usize];
        let abs_offset = slot.offset as libc::off_t;
        let ret = unsafe {
            libc::pread(
                tf.as_file().as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                abs_offset,
            )
        };
        assert_eq!(ret, buf.len() as isize);
        assert_eq!(
            u32::from_ne_bytes(buf[0..4].try_into().unwrap()),
            FILENAME_MAGIC
        );
        assert_eq!(
            u32::from_ne_bytes(buf[4..8].try_into().unwrap()) as usize,
            filename.len()
        );
        assert_eq!(
            u64::from_ne_bytes(buf[8..16].try_into().unwrap()),
            filename_fp
        );
        assert_eq!(&buf[16..16 + filename.len()], filename);

        let (_, outcome, existing) = filename_dict.lookup(filename);
        assert_eq!(outcome, InternOutcome::Hit);
        assert_eq!(existing.unwrap().offset, slot.offset);
        assert_eq!(stats.mmap_filename_inserts.load(Ordering::Relaxed), 1);
        assert_eq!(batch.mmap_filename_inserts, 1);
    }

    #[test]
    fn filename_oversize_entry_is_dropped() {
        let tf = tempfile::NamedTempFile::new().expect("tempfile");
        let fd = tf.as_file().as_raw_fd();
        let page: u64 = 4096;
        let filename_capacity: u64 = 64;
        unsafe {
            libc::ftruncate(fd, page as libc::off_t);
        }
        let filename_region = TaskEventRegion::new(fd, 0, page).unwrap();
        let mut dict = MetadataDict::new(
            filename_region,
            MetadataRingAllocator::new(filename_capacity, 0),
        );
        let stats = DictThreadStats::new();
        let mut batch = DictThreadStatsBatch::new();

        // 96 bytes payload > 64 byte ring capacity.
        let filename: Vec<u8> = (0..96).map(|i| b'a' + (i % 26) as u8).collect();
        let filename_fp = filename_fingerprint(&filename);
        let result = dict.persist_filename(filename_fp, &filename, &stats, &mut batch);
        assert!(result.is_none());
        assert_eq!(
            stats
                .metadata_filename_oversize_drops
                .load(Ordering::Relaxed),
            1
        );
        assert_eq!(batch.metadata_filename_oversize_drops, 1);
    }

    #[test]
    fn rebuild_from_rings_recovers_filename_dict() {
        let (tf, mut dict, mut filename_dict, stats, mut batch) = new_fixture();

        let filename = b"/lib/libc.so.6\0";
        let filename_fp = filename_fingerprint(filename);
        let fname_slot = dict
            .persist_filename(filename_fp, filename, &stats, &mut batch)
            .expect("filename persists");
        filename_dict.record(filename_fp, filename, fname_slot);

        let filename_used = dict.filename_ring.write_pos() as usize;
        let mut filename_bytes = vec![0u8; filename_used];
        let fd = tf.as_file().as_raw_fd();
        unsafe {
            libc::pread(
                fd,
                filename_bytes.as_mut_ptr() as *mut libc::c_void,
                filename_used,
                0,
            );
        }

        let mut rebuilt_filename_dict = SharedFilenameDict::new();
        let outcome = MetadataDict::rebuild_from_bytes(&filename_bytes, &mut rebuilt_filename_dict);
        assert_eq!(outcome.filenames_recovered, 1);

        let (_, fname_outcome, fname_existing) = rebuilt_filename_dict.lookup(filename);
        assert_eq!(fname_outcome, InternOutcome::Hit);
        assert_eq!(fname_existing.unwrap().offset, fname_slot.offset);
    }
}
