use anyhow::{Result, ensure};

use super::core::pmu_file::{PmuFileReader, pread_exact};
use super::task_event_index::{MmapSlot, TaskRecord};

/// Size of the reusable `pread` window for sequential TaskEventIndex scans.
///
/// 4 MiB matches `EmbeddedDictReader::scan_mmap`. It is an exact multiple of
/// the 64-byte slot size, so a slot never straddles two windows and no
/// assembly buffer is needed. Peak RSS becomes O(window + result set) instead
/// of O(region size).
const TASK_INDEX_WINDOW_BYTES: usize = 4 * 1024 * 1024;

fn region_size<T>(offset: u64, count: u32) -> Result<u64> {
    region_size_bytes(offset, count, std::mem::size_of::<T>())
}

fn file_size(reader: &PmuFileReader) -> Result<u64> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(reader.pmu_file().raw_fd(), &mut stat) } != 0 {
        anyhow::bail!("fstat failed: {}", std::io::Error::last_os_error());
    }
    Ok(u64::try_from(stat.st_size)?)
}

/// Read-only, `pread`-backed view of one fixed-size TaskEventIndex region.
///
/// Both consumers share this type:
///   * `ps` wants a full sequential scan in index order;
///   * `convert` / timeline want O(1) random access by tid.
///
/// Nothing is `mmap`ed, so merely having a large pre-allocated region does
/// not fault its pages into this process. `region_size` / `file_size`
/// validation is done once at open time, preserving the previous `map_region`
/// error contract (out-of-bounds region is an error, zero-size region is not).
pub(crate) struct TaskIndexReader {
    fd: i32,
    region_offset: u64,
    slot_count: u64,
    slot_size: usize,
}

impl TaskIndexReader {
    /// Open a region. `None` means the region is disabled (zero slots).
    pub(crate) fn open(
        reader: &PmuFileReader,
        offset: u64,
        slot_count: u32,
        slot_size: usize,
    ) -> Result<Option<Self>> {
        debug_assert_eq!(slot_size, 64, "TaskEventIndex slots are 64 bytes");
        let size = region_size_bytes(offset, slot_count, slot_size)?;
        if size == 0 {
            return Ok(None);
        }
        let file_size = file_size(reader)?;
        ensure!(
            offset.checked_add(size).is_some_and(|end| end <= file_size),
            "task metadata region extends beyond .pmu file"
        );
        Ok(Some(Self {
            fd: reader.pmu_file().raw_fd(),
            region_offset: offset,
            slot_count: slot_count as u64,
            slot_size,
        }))
    }

    /// Sequentially visit every slot in `[0, slot_count)` in ascending index
    /// order, reusing one window-sized buffer across the whole scan.
    ///
    /// A slot is always delivered as exactly `slot_size` bytes. Short reads
    /// are zero-filled by `pread_exact`, matching what an mmap of the same
    /// sparse region would have exposed.
    pub(crate) fn scan_slots<F>(&self, mut on_slot: F) -> Result<()>
    where
        F: FnMut(u64, &[u8]) -> Result<()>,
    {
        let slots_per_window = (TASK_INDEX_WINDOW_BYTES / self.slot_size).max(1) as u64;
        let mut window = vec![0u8; (slots_per_window as usize) * self.slot_size];
        let mut base = 0u64;
        while base < self.slot_count {
            let count = (self.slot_count - base).min(slots_per_window);
            let bytes = (count as usize) * self.slot_size;
            pread_exact(
                self.fd,
                self.region_offset + base * self.slot_size as u64,
                &mut window[..bytes],
            )?;
            // Hint the next window while this one is being consumed.
            let next_base = base + count;
            if next_base < self.slot_count {
                let next_bytes =
                    ((self.slot_count - next_base).min(slots_per_window) as usize) * self.slot_size;
                unsafe {
                    libc::posix_fadvise(
                        self.fd,
                        (self.region_offset + next_base * self.slot_size as u64) as libc::off_t,
                        next_bytes as libc::off_t,
                        libc::POSIX_FADV_WILLNEED,
                    );
                }
            }
            for i in 0..count {
                let start = (i as usize) * self.slot_size;
                on_slot(base + i, &window[start..start + self.slot_size])?;
            }
            base = next_base;
        }
        Ok(())
    }

    /// Read `count` consecutive slots starting at `base` in one `pread`.
    ///
    /// Used for O(1)-style random access (a tid's generation slots) and for
    /// the FIFO MMAP pool, which is at most two contiguous runs even when the
    /// ring has wrapped.
    pub(crate) fn read_range(&self, base: u64, count: u64) -> Result<Vec<u8>> {
        if count == 0 || base >= self.slot_count {
            return Ok(Vec::new());
        }
        let count = count.min(self.slot_count - base);
        let mut buf = vec![0u8; (count as usize) * self.slot_size];
        pread_exact(
            self.fd,
            self.region_offset + base * self.slot_size as u64,
            &mut buf,
        )?;
        Ok(buf)
    }
}

fn region_size_bytes(offset: u64, count: u32, slot_size: usize) -> Result<u64> {
    let size = (count as u64)
        .checked_mul(slot_size as u64)
        .ok_or_else(|| anyhow::anyhow!("task metadata region size overflow"))?;
    ensure!(
        size <= isize::MAX as u64 && offset <= libc::off_t::MAX as u64,
        "task metadata region exceeds platform limits"
    );
    offset
        .checked_add(size)
        .ok_or_else(|| anyhow::anyhow!("task metadata region end overflow"))?;
    Ok(size)
}

pub(crate) fn task_metadata_available(reader: &PmuFileReader) -> Result<bool> {
    let header = reader.header();
    let records_size =
        region_size::<TaskRecord>(header.task_pid_record_offset, header.task_pid_record_max)?;
    let maps_size =
        region_size::<MmapSlot>(header.task_mmap_pool_offset, header.task_mmap_pool_max)?;
    let file_size = file_size(reader)?;
    Ok(
        (records_size == 0 || header.task_pid_record_offset + records_size <= file_size)
            && (maps_size == 0 || header.task_mmap_pool_offset + maps_size <= file_size),
    )
}

/// Read-only view of the TaskRecord array, indexed as
/// `base = id * generation_depth`.
pub(crate) struct RawTaskRecords {
    reader: Option<TaskIndexReader>,
    record_max: u64,
    generation_depth: u64,
}

impl RawTaskRecords {
    pub(crate) fn open(reader: &PmuFileReader) -> Result<Self> {
        let header = reader.header();
        Ok(Self {
            reader: TaskIndexReader::open(
                reader,
                header.task_pid_record_offset,
                header.task_pid_record_max,
                std::mem::size_of::<TaskRecord>(),
            )?,
            record_max: header.task_pid_record_max as u64,
            generation_depth: header.task_pid_generation_depth.max(1) as u64,
        })
    }

    /// All generations for `id`, unmodified and in ascending slot order.
    ///
    /// Kept infallible (returns `Vec`, not `Result`) because the BPF collector,
    /// timeline query and convert all rely on that signature. A failed read
    /// degrades to "no records", identical to an absent region.
    pub(crate) fn records_for_id(&self, id: u32) -> Vec<TaskRecord> {
        let Some(reader) = &self.reader else {
            return Vec::new();
        };
        let base = id as u64 * self.generation_depth;
        if base >= self.record_max {
            return Vec::new();
        }
        let count = self.generation_depth.min(self.record_max - base);
        let Ok(bytes) = reader.read_range(base, count) else {
            return Vec::new();
        };
        bytes
            .as_chunks::<{ std::mem::size_of::<TaskRecord>() }>()
            .0
            .iter()
            .filter_map(|bytes| TaskRecord::from_bytes(bytes))
            .filter(|record| record.id == id)
            .collect()
    }
}

/// Read the MMAP slot pool in FIFO order.
///
/// Preserves the original contract exactly: `write_pos == 0` yields the whole
/// pool (including zero/invalid slots); otherwise the last `min(write_pos,
/// capacity)` slots are returned from the ring's oldest position, wrapping
/// through index 0. Zero and invalid slots are retained because convert's
/// startup-snapshot grouping uses them as separators.
pub(crate) fn read_mmap_slots_fifo(reader: &PmuFileReader) -> Result<Vec<MmapSlot>> {
    let header = reader.header();
    let capacity = header.task_mmap_pool_max as u64;
    let Some(index) = TaskIndexReader::open(
        reader,
        header.task_mmap_pool_offset,
        header.task_mmap_pool_max,
        std::mem::size_of::<MmapSlot>(),
    )?
    else {
        return Ok(Vec::new());
    };
    let used = header.task_mmap_write_pos.min(capacity);
    let (first, count) = if header.task_mmap_write_pos == 0 {
        (0, capacity)
    } else {
        (header.task_mmap_write_pos - used, used)
    };
    if count == 0 {
        return Ok(Vec::new());
    }

    // `first` is an absolute write cursor and can be far larger than the
    // ring. The original loop folded it with `(first + offset) % capacity`;
    // do the same here before splitting the FIFO into two contiguous runs:
    // [start, capacity) then [0, tail). At most two preads.
    let start = first % capacity;
    let first_run = count.min(capacity - start);
    let tail_run = count - first_run;
    let mut bytes = index.read_range(start, first_run)?;
    if tail_run > 0 {
        bytes.extend_from_slice(&index.read_range(0, tail_run)?);
    }

    Ok(bytes
        .as_chunks::<{ std::mem::size_of::<MmapSlot>() }>()
        .0
        .iter()
        .filter_map(|bytes| MmapSlot::from_bytes(bytes))
        .collect())
}

pub(crate) fn bound_task_lifetimes(records: &mut [TaskRecord]) {
    records.sort_by_key(|record| (record.id, record.fork_time_ns, record.creation_order));
    for index in 1..records.len() {
        if records[index - 1].id == records[index].id && records[index].fork_time_ns != 0 {
            let next_fork = records[index].fork_time_ns;
            if records[index - 1].exit_time_ns == 0 || records[index - 1].exit_time_ns > next_fork {
                records[index - 1].exit_time_ns = next_fork;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    use super::*;
    use crate::daemon::pmu::core::pmu_file::PmuFileHeader;

    fn fixture(
        header: PmuFileHeader,
        records: &[TaskRecord],
        maps: &[MmapSlot],
    ) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(12288).unwrap();
        file.write_all(header.to_bytes()).unwrap();
        for (index, record) in records.iter().enumerate() {
            assert_eq!(
                unsafe {
                    libc::pwrite(
                        file.as_raw_fd(),
                        (record as *const TaskRecord).cast(),
                        std::mem::size_of::<TaskRecord>(),
                        (header.task_pid_record_offset + index as u64 * 64) as libc::off_t,
                    )
                },
                64
            );
        }
        for (index, map) in maps.iter().enumerate() {
            assert_eq!(
                unsafe {
                    libc::pwrite(
                        file.as_raw_fd(),
                        (map as *const MmapSlot).cast(),
                        std::mem::size_of::<MmapSlot>(),
                        (header.task_mmap_pool_offset + index as u64 * 64) as libc::off_t,
                    )
                },
                64
            );
        }
        file
    }

    fn header() -> PmuFileHeader {
        PmuFileHeader {
            task_pid_record_offset: 4096,
            task_mmap_pool_offset: 8192,
            ..PmuFileHeader::default()
        }
    }

    #[test]
    fn raw_records_keep_all_matching_generations_without_canonicalizing() {
        let header = PmuFileHeader {
            task_pid_record_max: 6,
            task_pid_generation_depth: 3,
            ..header()
        };
        let mut records = vec![TaskRecord::ZERO; 6];
        records[3] = TaskRecord {
            id: 1,
            creation_order: 9,
            ..TaskRecord::ZERO
        };
        records[4] = TaskRecord {
            id: 99,
            ..TaskRecord::ZERO
        };
        records[5] = TaskRecord {
            id: 1,
            creation_order: 2,
            fork_time_ns: 100,
            ..TaskRecord::ZERO
        };
        let file = fixture(header, &records, &[]);
        let reader = PmuFileReader::open(file.path()).unwrap();
        let raw = RawTaskRecords::open(&reader).unwrap();
        assert_eq!(
            raw.records_for_id(1)
                .iter()
                .map(|record| record.creation_order)
                .collect::<Vec<_>>(),
            vec![9, 2]
        );
        let zero_records = raw.records_for_id(0);
        assert_eq!(zero_records.len(), 3);
        assert!(zero_records.iter().all(|record| record.id == 0));
        assert!(raw.records_for_id(2).is_empty());
        assert!(raw.records_for_id(u32::MAX).is_empty());
    }

    #[test]
    fn fifo_wrap_keeps_zero_and_invalid_slots() {
        let maps = [
            MmapSlot {
                pid: 1,
                len: 1,
                time_ns: 10,
                ..MmapSlot::ZERO
            },
            MmapSlot {
                pid: 2,
                len: 1,
                time_ns: 20,
                ..MmapSlot::ZERO
            },
            MmapSlot::ZERO,
            MmapSlot {
                pid: 7,
                len: 0,
                time_ns: 30,
                ..MmapSlot::ZERO
            },
        ];
        for (write_pos, expected) in [
            (6, vec![0, 7, 1, 2]),
            (0, vec![1, 2, 0, 7]),
            (2, vec![1, 2]),
            (u64::MAX, vec![7, 1, 2, 0]),
        ] {
            let file = fixture(
                PmuFileHeader {
                    task_mmap_pool_max: 4,
                    task_mmap_write_pos: write_pos,
                    ..header()
                },
                &[],
                &maps,
            );
            let reader = PmuFileReader::open(file.path()).unwrap();
            let slots = read_mmap_slots_fifo(&reader).unwrap();
            assert_eq!(
                slots.iter().map(|slot| slot.pid).collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn empty_regions_return_empty() {
        let file = fixture(header(), &[], &[]);
        let reader = PmuFileReader::open(file.path()).unwrap();
        assert!(
            RawTaskRecords::open(&reader)
                .unwrap()
                .records_for_id(1)
                .is_empty()
        );
        assert!(read_mmap_slots_fifo(&reader).unwrap().is_empty());
    }

    #[test]
    fn metadata_checks_actual_eof_after_reader_open() {
        let file = fixture(
            PmuFileHeader {
                task_pid_record_max: 4,
                task_mmap_pool_max: 4,
                ..header()
            },
            &[],
            &[],
        );
        let reader = PmuFileReader::open(file.path()).unwrap();
        assert!(task_metadata_available(&reader).unwrap());
        file.as_file().set_len(8192).unwrap();
        assert!(!task_metadata_available(&reader).unwrap());
        assert!(read_mmap_slots_fifo(&reader).is_err());
        file.as_file().set_len(4096).unwrap();
        assert!(RawTaskRecords::open(&reader).is_err());
    }

    #[test]
    fn region_arithmetic_rejects_overflow() {
        assert!(region_size::<TaskRecord>(u64::MAX - 63, 1).is_err());
    }

    /// Build a sparse file whose TaskRecord region spans more than one 4 MiB
    /// window. `slots` is the declared capacity; only a few slots are written.
    fn large_fixture(
        slots: u32,
        written: &[(u64, TaskRecord)],
        version: u32,
        generation_depth: u32,
    ) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let record_offset = 4096u64;
        let region_bytes = slots as u64 * 64;
        file.as_file()
            .set_len(record_offset + region_bytes)
            .unwrap();
        let header = PmuFileHeader {
            version,
            task_pid_record_offset: record_offset,
            task_pid_record_max: slots,
            task_pid_generation_depth: generation_depth,
            task_mmap_pool_offset: record_offset + region_bytes,
            task_mmap_pool_max: 0,
            ..PmuFileHeader::default()
        };
        file.write_all(header.to_bytes()).unwrap();
        for (index, record) in written {
            assert_eq!(
                unsafe {
                    libc::pwrite(
                        file.as_raw_fd(),
                        (record as *const TaskRecord).cast(),
                        64,
                        (record_offset + index * 64) as libc::off_t,
                    )
                },
                64
            );
        }
        file
    }

    fn record(id: u32, creation_order: u32) -> TaskRecord {
        TaskRecord {
            id,
            tgid: id,
            creation_order,
            ..TaskRecord::ZERO
        }
    }

    #[test]
    fn sequential_scan_reads_slots_across_the_4mib_window_boundary() {
        // 4 MiB / 64 B = 65536 slots per window. Place records on both sides
        // of the boundary and at the very last slot to prove no slot is lost
        // or split between windows.
        const SLOTS_PER_WINDOW: u64 = 4 * 1024 * 1024 / 64;
        let slots = (SLOTS_PER_WINDOW + 100) as u32;
        let boundary = [
            (SLOTS_PER_WINDOW - 1, record(11, 1)),
            (SLOTS_PER_WINDOW, record(22, 2)),
            (SLOTS_PER_WINDOW + 1, record(33, 3)),
            (slots as u64 - 1, record(44, 4)),
        ];
        let file = large_fixture(slots, &boundary, 20, 1);
        let reader = PmuFileReader::open(file.path()).unwrap();
        let index = TaskIndexReader::open(&reader, 4096, slots, 64)
            .unwrap()
            .unwrap();

        let mut seen = Vec::new();
        index
            .scan_slots(|slot_index, bytes| {
                let task = TaskRecord::from_bytes(bytes).unwrap();
                if task.id != 0 {
                    seen.push((slot_index, task.id, task.creation_order));
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(seen.len(), 4);
        assert_eq!(seen[0], (SLOTS_PER_WINDOW - 1, 11, 1));
        assert_eq!(seen[1], (SLOTS_PER_WINDOW, 22, 2));
        assert_eq!(seen[2], (SLOTS_PER_WINDOW + 1, 33, 3));
        assert_eq!(seen[3], (slots as u64 - 1, 44, 4));
    }

    #[test]
    fn short_reads_at_eof_are_zero_filled_like_mmap() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(16).unwrap();
        file.write_all(&[1u8; 16]).unwrap();
        let mut buf = [0xAAu8; 64];
        let n = pread_exact(file.as_raw_fd(), 0, &mut buf).unwrap();
        assert_eq!(n, 16);
        assert_eq!(&buf[..16], &[1u8; 16]);
        assert_eq!(&buf[16..], &[0u8; 48]);
    }

    #[test]
    fn legacy_v19_header_reads_task_index_the_same_way() {
        // With generation_depth = 1, `records_for_id(id)` reads slot `id`.
        let file = large_fixture(
            12,
            &[(0, record(0, 0)), (7, record(7, 9)), (8, record(8, 1))],
            19,
            1,
        );
        let reader = PmuFileReader::open(file.path()).unwrap();
        let raw = RawTaskRecords::open(&reader).unwrap();
        let ids: Vec<u32> = raw.records_for_id(7).iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![7]);
        assert_eq!(raw.records_for_id(8).len(), 1);
        assert!(raw.records_for_id(9).is_empty());
    }

    #[test]
    fn random_read_range_batches_all_generations() {
        let file = large_fixture(
            6,
            &[(3, record(1, 9)), (4, record(1, 2)), (5, record(1, 3))],
            20,
            3,
        );
        let reader = PmuFileReader::open(file.path()).unwrap();
        let raw = RawTaskRecords::open(&reader).unwrap();
        let orders: Vec<u32> = raw
            .records_for_id(1)
            .iter()
            .map(|r| r.creation_order)
            .collect();
        // All generations of id 1, in slot order, none dropped.
        assert_eq!(orders, vec![9, 2, 3]);
        assert!(raw.records_for_id(2).is_empty());
        assert!(raw.records_for_id(u32::MAX).is_empty());
    }

    #[test]
    fn disabled_regions_and_zero_capacity_do_not_map() {
        let file = fixture(
            PmuFileHeader {
                task_pid_record_offset: 0,
                task_pid_record_max: 0,
                task_mmap_pool_offset: 0,
                task_mmap_pool_max: 0,
                ..header()
            },
            &[],
            &[],
        );
        let reader = PmuFileReader::open(file.path()).unwrap();
        assert!(TaskIndexReader::open(&reader, 0, 0, 64).unwrap().is_none());
        assert!(
            RawTaskRecords::open(&reader)
                .unwrap()
                .records_for_id(1)
                .is_empty()
        );
        assert!(read_mmap_slots_fifo(&reader).unwrap().is_empty());
    }

    #[test]
    fn out_of_bounds_region_is_rejected_at_open() {
        let file = fixture(
            PmuFileHeader {
                task_pid_record_max: 4096,
                ..header()
            },
            &[],
            &[],
        );
        let reader = PmuFileReader::open(file.path()).unwrap();
        assert!(TaskIndexReader::open(&reader, 4096, 4096, 64).is_err());
        assert!(RawTaskRecords::open(&reader).is_err());
    }

    #[test]
    fn lifetimes_are_bounded_only_by_the_next_same_id_fork() {
        let mut records = vec![
            TaskRecord {
                id: 2,
                fork_time_ns: 50,
                ..TaskRecord::ZERO
            },
            TaskRecord {
                id: 1,
                fork_time_ns: 300,
                ..TaskRecord::ZERO
            },
            TaskRecord {
                id: 1,
                fork_time_ns: 100,
                exit_time_ns: 200,
                ..TaskRecord::ZERO
            },
            TaskRecord {
                id: 1,
                fork_time_ns: 0,
                exit_time_ns: 500,
                ..TaskRecord::ZERO
            },
        ];
        bound_task_lifetimes(&mut records);
        assert_eq!(
            records
                .iter()
                .map(|record| record.exit_time_ns)
                .collect::<Vec<_>>(),
            vec![100, 200, 0, 0]
        );
    }
}
