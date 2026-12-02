use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

pub const MAX_STACK: usize = 32;
pub const STATE_SLEEP: u32 = 1;
pub const STATE_DISK_SLEEP: u32 = 2;
pub const STATE_RUNNABLE: u32 = 3;
pub const FLAG_KERNEL_ERROR: u32 = 1 << 0;
pub const FLAG_USER_ERROR: u32 = 1 << 1;
pub const FLAG_KERNEL_TRUNCATED: u32 = 1 << 2;
pub const FLAG_USER_TRUNCATED: u32 = 1 << 3;
pub const FLAG_MISSING_WAKEUP: u32 = 1 << 4;
pub const FLAG_INCOMPLETE: u32 = 1 << 5;
pub const FLAG_TASK_EXIT: u32 = 1 << 6;
pub const FLAG_EARLY_WAKEUP: u32 = 1 << 7;
pub const FLAG_PREEMPTED: u32 = 1 << 8;
pub const UNKNOWN_CPU: u32 = u32::MAX;
pub const RECORD_SIZE: usize = 608;
pub const SLOT_SIZE: u64 = 672;
pub const SLOT_SIZE_V2: u64 = 712;
pub const SOURCE_PROC: u32 = 1;
pub const SOURCE_CURRENT: u32 = 2;
pub const SOURCE_LIFECYCLE: u32 = 3;
pub const IDENTITY_UNCERTAIN: u32 = 1;
const OBSERVED_IDENTITY_SIZE: usize = 40;
const RECORD_OFFSET: usize = 32;
#[cfg(test)]
const CHECKSUM_OFFSET: usize = RECORD_OFFSET + RECORD_SIZE;
#[cfg(test)]
const COMMIT_OFFSET: usize = CHECKSUM_OFFSET + 8;
pub const MAX_WINDOW_RECORDS: usize = 10_000;
const MAGIC: &[u8; 8] = b"SYSTOTST";
const HEADER_SIZE: usize = 256;
const HEADER_REGION: u64 = 4096;
const BLOCK_SLOTS: u64 = 128;
const INDEX_SIZE: u64 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Record {
    pub start_ns: u64,
    pub end_ns: u64,
    pub task_start_ns: u64,
    pub process_start_ns: u64,
    pub tgid: u32,
    pub tid: u32,
    pub state: u32,
    pub flags: u32,
    pub entry_cpu: u32,
    pub wake_cpu: u32,
    pub run_cpu: u32,
    pub kernel_result: i32,
    pub user_result: i32,
    pub pad: u32,
    pub comm: [u8; 16],
    pub kernel_stack: [u64; MAX_STACK],
    pub user_stack: [u64; MAX_STACK],
    pub pad_end: u64,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            start_ns: 0,
            end_ns: 0,
            task_start_ns: 0,
            process_start_ns: 0,
            tgid: 0,
            tid: 0,
            state: 0,
            flags: 0,
            entry_cpu: UNKNOWN_CPU,
            wake_cpu: UNKNOWN_CPU,
            run_cpu: UNKNOWN_CPU,
            kernel_result: 0,
            user_result: 0,
            pad: 0,
            comm: [0; 16],
            kernel_stack: [0; MAX_STACK],
            user_stack: [0; MAX_STACK],
            pad_end: 0,
        }
    }
}

impl Record {
    pub(crate) fn validate(&self) -> io::Result<()> {
        self.validate_version(1)
    }

    pub(crate) fn validate_version(&self, version: u32) -> io::Result<()> {
        if self.start_ns > self.end_ns
            || self.tgid == 0
            || self.tid == 0
            || self.tgid > i32::MAX as u32
            || self.tid > i32::MAX as u32
            || !(STATE_SLEEP..=STATE_RUNNABLE).contains(&self.state)
            || self.flags & !0x1ff != 0
            || self.pad != 0
            || self.pad_end != 0
        {
            return Err(invalid("invalid taskstate record"));
        }
        for result in [self.kernel_result, self.user_result] {
            let valid = match version {
                1 => result <= (MAX_STACK * 8) as i32 && (result < 0 || result % 8 == 0),
                2 => result <= 16_383,
                _ => false,
            };
            if !valid {
                return Err(invalid("invalid taskstate stack helper result"));
            }
        }
        Ok(())
    }

    pub fn wallclock_ns(&self, offset_ns: i64) -> Option<(u64, u64)> {
        Some((
            self.start_ns.checked_add_signed(offset_ns)?,
            self.end_ns.checked_add_signed(offset_ns)?,
        ))
    }

    fn encode(&self) -> [u8; RECORD_SIZE] {
        let mut bytes = [0; RECORD_SIZE];
        let mut out = Encoder::new(&mut bytes);
        for value in [
            self.start_ns,
            self.end_ns,
            self.task_start_ns,
            self.process_start_ns,
        ] {
            out.u64(value);
        }
        for value in [
            self.tgid,
            self.tid,
            self.state,
            self.flags,
            self.entry_cpu,
            self.wake_cpu,
            self.run_cpu,
            self.kernel_result as u32,
            self.user_result as u32,
        ] {
            out.u32(value);
        }
        out.u32(0);
        out.bytes(&self.comm);
        for value in self.kernel_stack.iter().chain(&self.user_stack) {
            out.u64(*value);
        }
        out.u64(0);
        bytes
    }

    #[cfg(test)]
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_version(bytes, 1)
    }

    fn decode_version(bytes: &[u8], version: u32) -> io::Result<Self> {
        let mut input = Decoder::new(bytes);
        let mut record = Self {
            start_ns: input.u64(),
            end_ns: input.u64(),
            task_start_ns: input.u64(),
            process_start_ns: input.u64(),
            tgid: input.u32(),
            tid: input.u32(),
            state: input.u32(),
            flags: input.u32(),
            entry_cpu: input.u32(),
            wake_cpu: input.u32(),
            run_cpu: input.u32(),
            kernel_result: input.u32() as i32,
            user_result: input.u32() as i32,
            pad: input.u32(),
            ..Default::default()
        };
        record.comm.copy_from_slice(input.bytes(16));
        for value in record.kernel_stack.iter_mut().chain(&mut record.user_stack) {
            *value = input.u64();
        }
        record.pad_end = input.u64();
        record.validate_version(version)?;
        Ok(record)
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct ObservedIdentity {
    pub thread_generation: u64,
    pub process_generation: u64,
    pub start_ticks: u64,
    pub confirmed_ns: u64,
    pub source: u32,
    pub flags: u32,
}

impl ObservedIdentity {
    fn validate(&self, record: &Record) -> io::Result<()> {
        if record.task_start_ns != 0
            || record.process_start_ns != 0
            || self.thread_generation == 0
            || self.process_generation == 0
            || self.confirmed_ns == 0
            || !(SOURCE_PROC..=SOURCE_LIFECYCLE).contains(&self.source)
            || self.flags & !IDENTITY_UNCERTAIN != 0
        {
            return Err(invalid(
                "invalid taskstate observed identity or legacy birth fields",
            ));
        }
        Ok(())
    }

    fn encode(&self) -> [u8; OBSERVED_IDENTITY_SIZE] {
        let mut bytes = [0; OBSERVED_IDENTITY_SIZE];
        let mut out = Encoder::new(&mut bytes);
        out.u64(self.thread_generation);
        out.u64(self.process_generation);
        out.u64(self.start_ticks);
        out.u64(self.confirmed_ns);
        out.u32(self.source);
        out.u32(self.flags);
        bytes
    }

    fn decode(bytes: &[u8]) -> Self {
        let mut input = Decoder::new(bytes);
        Self {
            thread_generation: input.u64(),
            process_generation: input.u64(),
            start_ticks: input.u64(),
            confirmed_ns: input.u64(),
            source: input.u32(),
            flags: input.u32(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pairing {
    pub pmu_creation_ns: u64,
    pub pmu_version: u32,
    pub pmu_file_size: u64,
    pub pmu_ring_stride: u64,
    pub pmu_num_nodes: u32,
    pub pmu_sample_type: u64,
}

impl Pairing {
    pub fn from_pmu(header: &crate::daemon::pmu::core::pmu_file::PmuFileHeader, size: u64) -> Self {
        Self {
            pmu_creation_ns: header.creation_timestamp_ns,
            pmu_version: header.version,
            pmu_file_size: size,
            pmu_ring_stride: header.ring_buffer_stride,
            pmu_num_nodes: header.num_numa_nodes,
            pmu_sample_type: header.sample_type,
        }
    }

    pub fn validate_pmu(
        &self,
        header: &crate::daemon::pmu::core::pmu_file::PmuFileHeader,
        size: u64,
    ) -> io::Result<()> {
        if *self != Self::from_pmu(header, size) {
            return Err(invalid("taskstate and PMU pairing mismatch"));
        }
        Ok(())
    }

    fn encode(&self, out: &mut Encoder<'_>) {
        out.u64(self.pmu_creation_ns);
        out.u32(self.pmu_version);
        out.u64(self.pmu_file_size);
        out.u64(self.pmu_ring_stride);
        out.u32(self.pmu_num_nodes);
        out.u64(self.pmu_sample_type);
    }

    fn decode(input: &mut Decoder<'_>) -> Self {
        Self {
            pmu_creation_ns: input.u64(),
            pmu_version: input.u32(),
            pmu_file_size: input.u64(),
            pmu_ring_stride: input.u64(),
            pmu_num_nodes: input.u32(),
            pmu_sample_type: input.u64(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub boot_id: [u8; 16],
    pub pairing: Pairing,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LossCounts {
    pub context_full: u64,
    pub ringbuf_lost: u64,
    pub kernel_stack_failed: u64,
    pub user_stack_failed: u64,
    pub identity_mismatch: u64,
    pub duplicate_wakeup: u64,
    pub transition_missed: u64,
    pub core_read_failed: u64,
    pub wake_map_full: u64,
    pub decode_errors: u64,
    pub write_errors: u64,
}

impl LossCounts {
    pub fn from_counters(counts: [u64; 9]) -> Self {
        Self {
            context_full: counts[0],
            ringbuf_lost: counts[1],
            kernel_stack_failed: counts[2],
            user_stack_failed: counts[3],
            identity_mismatch: counts[4],
            duplicate_wakeup: counts[5],
            transition_missed: counts[6],
            core_read_failed: counts[7],
            wake_map_full: counts[8],
            decode_errors: 0,
            write_errors: 0,
        }
    }

    fn counters(self) -> [u64; 9] {
        [
            self.context_full,
            self.ringbuf_lost,
            self.kernel_stack_failed,
            self.user_stack_failed,
            self.identity_mismatch,
            self.duplicate_wakeup,
            self.transition_missed,
            self.core_read_failed,
            self.wake_map_full,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub version: u32,
    pub identity: Identity,
    pub file_size: u64,
    pub capacity: u64,
    pub write_seq: u64,
    pub overwritten: u64,
    pub loss: LossCounts,
    pub session_start_wallclock_ns: u64,
    pub session_end_wallclock_ns: u64,
    pub offset_ns: i64,
    pub clock_ticks: u64,
    pub unclean_sessions: u64,
    revision: u64,
}

impl Header {
    pub fn retained(&self) -> u64 {
        self.write_seq.min(self.capacity)
    }

    fn blocks(&self) -> u64 {
        self.capacity.div_ceil(BLOCK_SLOTS)
    }

    fn slots_offset(&self) -> u64 {
        HEADER_REGION + self.blocks() * INDEX_SIZE
    }

    fn slot_size(&self) -> u64 {
        if self.version == 2 {
            SLOT_SIZE_V2
        } else {
            SLOT_SIZE
        }
    }

    fn record_offset(&self) -> usize {
        RECORD_OFFSET
            + if self.version == 2 {
                OBSERVED_IDENTITY_SIZE
            } else {
                0
            }
    }

    fn slot_offset(&self, sequence: u64) -> u64 {
        self.slots_offset() + ((sequence - 1) % self.capacity) * self.slot_size()
    }

    fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut bytes = [0; HEADER_SIZE];
        let mut out = Encoder::new(&mut bytes);
        out.bytes(MAGIC);
        out.u32(self.version);
        out.u32(HEADER_SIZE as u32);
        out.u32(self.slot_size() as u32);
        out.u32(BLOCK_SLOTS as u32);
        out.u64(self.revision);
        out.bytes(&self.identity.boot_id);
        self.identity.pairing.encode(&mut out);
        for value in [
            self.file_size,
            self.capacity,
            self.write_seq,
            self.overwritten,
        ] {
            out.u64(value);
        }
        for value in self.loss.counters() {
            out.u64(value);
        }
        for value in [
            self.loss.decode_errors,
            self.loss.write_errors,
            self.session_start_wallclock_ns,
            self.session_end_wallclock_ns,
            self.offset_ns as u64,
            self.clock_ticks,
            self.unclean_sessions,
        ] {
            out.u64(value);
        }
        let sum = checksum(&bytes[..HEADER_SIZE - 8]);
        bytes[HEADER_SIZE - 8..].copy_from_slice(&sum.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8; HEADER_SIZE], actual_size: u64) -> io::Result<Self> {
        let mut input = Decoder::new(bytes);
        if input.bytes(8) != MAGIC {
            return Err(invalid("unsupported taskstate file magic"));
        }
        let version = input.u32();
        let slot_size = match version {
            1 => SLOT_SIZE,
            2 => SLOT_SIZE_V2,
            _ => return Err(invalid("unsupported taskstate file version")),
        };
        if input.u32() != HEADER_SIZE as u32
            || input.u32() != slot_size as u32
            || input.u32() != BLOCK_SLOTS as u32
        {
            return Err(invalid("unsupported taskstate file layout"));
        }
        let revision = input.u64();
        let mut boot_id = [0; 16];
        boot_id.copy_from_slice(input.bytes(16));
        let header = Self {
            version,
            identity: Identity {
                boot_id,
                pairing: Pairing::decode(&mut input),
            },
            file_size: input.u64(),
            capacity: input.u64(),
            write_seq: input.u64(),
            overwritten: input.u64(),
            loss: {
                let mut loss = LossCounts::from_counters(std::array::from_fn(|_| input.u64()));
                loss.decode_errors = input.u64();
                loss.write_errors = input.u64();
                loss
            },
            session_start_wallclock_ns: input.u64(),
            session_end_wallclock_ns: input.u64(),
            offset_ns: input.u64() as i64,
            clock_ticks: input.u64(),
            unclean_sessions: input.u64(),
            revision,
        };
        if header.file_size != actual_size
            || header.capacity == 0
            || header.revision <= header.write_seq
            || (header.write_seq != 0
                && (header.clock_ticks == 0 || header.session_start_wallclock_ns == 0))
            || header.overwritten != header.write_seq.saturating_sub(header.capacity)
            || layout_capacity(actual_size, slot_size)? != header.capacity
        {
            return Err(invalid("invalid taskstate header bounds or counters"));
        }
        Ok(header)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRecord {
    pub sequence: u64,
    pub offset_ns: i64,
    pub clock_ticks: u64,
    pub session_start_wallclock_ns: u64,
    pub record: Record,
    pub observed: Option<ObservedIdentity>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Index {
    min_start: u64,
    max_end: u64,
    sequence: u64,
}

impl Index {
    fn include(&mut self, start: u64, end: u64, sequence: u64) {
        self.min_start = if self.sequence == 0 {
            start
        } else {
            self.min_start.min(start)
        };
        self.max_end = self.max_end.max(end);
        self.sequence = sequence;
    }

    fn encode(&self) -> [u8; INDEX_SIZE as usize] {
        if self.sequence == 0 {
            return [0; INDEX_SIZE as usize];
        }
        let mut bytes = [0; INDEX_SIZE as usize];
        bytes[..8].copy_from_slice(&self.min_start.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.max_end.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.sequence.to_le_bytes());
        let sum = checksum(&bytes[..24]);
        bytes[24..].copy_from_slice(&sum.to_le_bytes());
        bytes
    }
}

/// Why there is no lock here
///
/// A `.taskstate` file has exactly one writer by construction: the daemon
/// refuses a second instance via its pid file, and long-running deployments
/// reuse a single `timeline-<timestamp>.taskstate` ring across restarts
/// (see `lifecycle.rs`). `taskstate::build()` owns the single `Writer`.
/// Readers run in the separate `systop timeline` CLI process and never write.
/// `create_new(true)` makes fresh creation atomic, the reuse branch reopens
/// an existing ring, and `check_file` rejects unsafe paths, so a file lock
/// (flock or POSIX record lock) would only add failure modes -- notably a
/// forked child inheriting the locked open file description and making a
/// legitimate reopen fail.

pub struct Writer {
    file: File,
    header: Header,
    indexes: Vec<Index>,
    fresh_block: Index,
    baseline_loss: LossCounts,
    session_started: bool,
}

impl Writer {
    pub fn open(path: &Path, size: u64, pairing: Pairing, boot_id: [u8; 16]) -> io::Result<Self> {
        Self::create_v2(path, size, Identity { boot_id, pairing })
    }

    pub fn begin_session(
        &mut self,
        offset_ns: i64,
        start_wallclock_ns: u64,
        clock_ticks: u64,
    ) -> io::Result<()> {
        if self.session_started
            || start_wallclock_ns == 0
            || clock_ticks == 0
            || (self.header.retained() != 0 && self.header.clock_ticks != clock_ticks)
        {
            return Err(invalid("invalid taskstate session or clock ticks mismatch"));
        }
        if self.header.session_start_wallclock_ns > 0 && self.header.session_end_wallclock_ns == 0 {
            self.header.unclean_sessions = self.header.unclean_sessions.saturating_add(1);
        }
        self.header.offset_ns = offset_ns;
        self.header.clock_ticks = clock_ticks;
        self.header.session_start_wallclock_ns = start_wallclock_ns;
        self.header.session_end_wallclock_ns = 0;
        self.publish_header()?;
        self.session_started = true;
        Ok(())
    }

    #[cfg(test)]
    pub fn create_or_open(path: &Path, size: u64, identity: Identity) -> io::Result<Self> {
        Self::create_version(path, size, identity, 1)
    }

    pub fn create_v2(path: &Path, size: u64, identity: Identity) -> io::Result<Self> {
        if layout_capacity(size, SLOT_SIZE_V2).is_err()
            && Reader::open(path).is_ok_and(|reader| reader.header.version == 1)
        {
            return Err(invalid(
                "taskstate v1 is read-only; choose a new path for v2 collection",
            ));
        }
        Self::create_version(path, size, identity, 2)
    }

    fn create_version(
        path: &Path,
        size: u64,
        identity: Identity,
        version: u32,
    ) -> io::Result<Self> {
        let slot_size = if version == 2 {
            SLOT_SIZE_V2
        } else {
            SLOT_SIZE
        };
        let capacity = layout_capacity(size, slot_size)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
        let (file, created) = match options.create_new(true).open(path) {
            Ok(file) => (file, true),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                (options.create_new(false).create(false).open(path)?, false)
            }
            Err(error) => return Err(error),
        };
        check_file(&file, true)?;
        let header = if created {
            file.set_len(size)?;
            let header = Header {
                version,
                identity,
                file_size: size,
                capacity,
                write_seq: 0,
                overwritten: 0,
                loss: LossCounts::default(),
                session_start_wallclock_ns: 0,
                session_end_wallclock_ns: 0,
                offset_ns: 0,
                clock_ticks: 0,
                unclean_sessions: 0,
                revision: 1,
            };
            file.write_all_at(&header.encode(), HEADER_SIZE as u64)?;
            file.sync_data()?;
            header
        } else {
            let header = read_header(&file)?;
            if header.version != version {
                return Err(invalid(if header.version == 1 {
                    "taskstate v1 is read-only; choose a new path for v2 collection"
                } else {
                    "taskstate writer version mismatch"
                }));
            }
            if header.identity != identity || header.file_size != size {
                return Err(invalid(
                    "taskstate file boot, PMU pairing or capacity mismatch",
                ));
            }
            header
        };
        if header.write_seq >= header.capacity {
            let oldest = header.write_seq - header.capacity + 1;
            read_slot(&file, &header, oldest).map_err(|error| {
                if error.kind() == ErrorKind::WouldBlock {
                    invalid("unpublished write overwrote retained taskstate data; cannot safely recover")
                } else {
                    error
                }
            })?;
        }
        let count =
            usize::try_from(header.blocks()).map_err(|_| invalid("too many taskstate blocks"))?;
        let mut indexes = Vec::new();
        indexes
            .try_reserve_exact(count)
            .map_err(|_| io::Error::other("taskstate index allocation failed"))?;
        for block in 0..header.blocks() {
            let index = match read_index(&file, block) {
                Ok(index) if index.sequence <= header.write_seq => index,
                Ok(_) => rebuild_index(&file, &header, block)?,
                Err(error) if error.kind() == ErrorKind::InvalidData => {
                    rebuild_index(&file, &header, block)?
                }
                Err(error) => return Err(error),
            };
            indexes.push(index);
        }
        let mut writer = Self {
            file,
            header,
            indexes,
            fresh_block: Index::default(),
            baseline_loss: header.loss,
            session_started: false,
        };
        let next_slot = writer.header.write_seq % writer.header.capacity;
        let prefix = next_slot % BLOCK_SLOTS;
        if prefix != 0 {
            for sequence in writer.header.write_seq - prefix + 1..=writer.header.write_seq {
                let stored = read_slot(&writer.file, &writer.header, sequence)?;
                let (start, end) = stored
                    .record
                    .wallclock_ns(stored.offset_ns)
                    .ok_or_else(|| invalid("taskstate wallclock overflow"))?;
                writer.fresh_block.include(start, end, sequence);
            }
        }
        Ok(writer)
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    #[cfg(test)]
    pub fn append(&mut self, record: &Record) -> io::Result<()> {
        self.append_record(record, None)
    }

    pub fn append_observed(
        &mut self,
        record: &Record,
        observed: ObservedIdentity,
    ) -> io::Result<()> {
        self.append_record(record, Some(observed))
    }

    fn append_record(
        &mut self,
        record: &Record,
        observed: Option<ObservedIdentity>,
    ) -> io::Result<()> {
        record.validate_version(self.header.version)?;
        match (self.header.version, observed) {
            (2, Some(identity)) => identity.validate(record)?,
            (1, None) if cfg!(test) => {}
            _ => return Err(invalid("taskstate writer record version mismatch")),
        }
        if !self.session_started || self.header.session_end_wallclock_ns != 0 {
            return Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "taskstate session not started or already finished",
            ));
        }
        self.header
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("taskstate revision exhausted"))?;
        let sequence = self
            .header
            .write_seq
            .checked_add(1)
            .ok_or_else(|| invalid("taskstate sequence exhausted"))?;
        let offset = self.header.slot_offset(sequence);
        let record_offset = self.header.record_offset();
        let checksum_offset = record_offset + RECORD_SIZE;
        let commit_offset = checksum_offset + 8;
        let mut buffer = [0; SLOT_SIZE_V2 as usize];
        let bytes = &mut buffer[..self.header.slot_size() as usize];
        bytes[..8].copy_from_slice(&sequence.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.header.offset_ns.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.header.clock_ticks.to_le_bytes());
        bytes[24..32].copy_from_slice(&self.header.session_start_wallclock_ns.to_le_bytes());
        if let Some(identity) = observed {
            bytes[RECORD_OFFSET..record_offset].copy_from_slice(&identity.encode());
        }
        bytes[record_offset..checksum_offset].copy_from_slice(&record.encode());
        let sum = checksum(&bytes[..checksum_offset]);
        bytes[checksum_offset..commit_offset].copy_from_slice(&sum.to_le_bytes());
        let (start, end) = record
            .wallclock_ns(self.header.offset_ns)
            .ok_or_else(|| invalid("taskstate wallclock overflow"))?;
        self.file
            .write_all_at(&[0; 8], offset + commit_offset as u64)?;
        self.file.write_all_at(bytes, offset)?;
        self.file
            .write_all_at(&sequence.to_le_bytes(), offset + commit_offset as u64)?;
        let slot = (sequence - 1) % self.header.capacity;
        let block = (slot / BLOCK_SLOTS) as usize;
        if slot.is_multiple_of(BLOCK_SLOTS) {
            self.fresh_block = Index::default();
        }
        self.fresh_block.include(start, end, sequence);
        self.indexes[block].include(start, end, sequence);
        if (slot + 1).is_multiple_of(BLOCK_SLOTS) || slot + 1 == self.header.capacity {
            self.indexes[block] = self.fresh_block;
        }
        self.file.write_all_at(
            &self.indexes[block].encode(),
            HEADER_REGION + block as u64 * INDEX_SIZE,
        )?;
        self.header.write_seq = sequence;
        self.header.overwritten = sequence.saturating_sub(self.header.capacity);
        self.publish_header()
    }

    pub fn checkpoint(&mut self, loss: LossCounts) -> io::Result<()> {
        if !self.session_started || self.header.session_end_wallclock_ns != 0 {
            return Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "taskstate session not started or already finished",
            ));
        }
        let mut counts = self.baseline_loss.counters();
        for (total, count) in counts.iter_mut().zip(loss.counters()) {
            *total = total.saturating_add(count);
        }
        self.header.loss = LossCounts {
            decode_errors: self
                .baseline_loss
                .decode_errors
                .saturating_add(loss.decode_errors),
            write_errors: self
                .baseline_loss
                .write_errors
                .saturating_add(loss.write_errors),
            ..LossCounts::from_counters(counts)
        };
        self.publish_header()
    }

    #[cfg(test)]
    pub fn finish(&mut self, loss: LossCounts) -> io::Result<()> {
        self.finish_at(loss, monotonic_ns()?)
    }

    pub fn finish_at(&mut self, loss: LossCounts, cutoff_ns: u64) -> io::Result<()> {
        if self.session_started && self.header.session_end_wallclock_ns != 0 {
            return self.file.sync_all();
        }
        let end = cutoff_ns
            .checked_add_signed(self.header.offset_ns)
            .filter(|end| *end >= self.header.session_start_wallclock_ns && *end != 0)
            .ok_or_else(|| invalid("invalid taskstate session end time"))?;
        self.checkpoint(loss)?;
        self.header.session_end_wallclock_ns = end;
        self.publish_header()?;
        self.file.sync_all()
    }

    fn publish_header(&mut self) -> io::Result<()> {
        self.header.revision = self
            .header
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("taskstate revision exhausted"))?;
        self.file.write_all_at(
            &self.header.encode(),
            (self.header.revision % 2) * HEADER_SIZE as u64,
        )
    }
}

pub struct Reader {
    file: File,
    header: Header,
}

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        check_file(&file, false)?;
        let header = read_header(&file)?;
        Ok(Self { file, header })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn validate_pairing(&self, pairing: Pairing) -> io::Result<()> {
        if self.header.identity.pairing != pairing {
            return Err(invalid("taskstate and PMU pairing mismatch"));
        }
        Ok(())
    }

    pub fn validate_pmu(
        &self,
        header: &crate::daemon::pmu::core::pmu_file::PmuFileHeader,
        size: u64,
    ) -> io::Result<()> {
        self.header.identity.pairing.validate_pmu(header, size)
    }

    pub fn read_window(
        &self,
        from: u64,
        to: u64,
        pid: Option<u32>,
        tid: Option<u32>,
        limit: usize,
    ) -> io::Result<Vec<StoredRecord>> {
        self.query(from, to, pid, tid, limit, false)
    }

    pub fn read_wallclock_window(
        &self,
        from: u64,
        to: u64,
        pid: Option<u32>,
        tid: Option<u32>,
        limit: usize,
    ) -> io::Result<Vec<StoredRecord>> {
        self.query(from, to, pid, tid, limit, true)
    }

    fn query(
        &self,
        from: u64,
        to: u64,
        pid: Option<u32>,
        tid: Option<u32>,
        limit: usize,
        wallclock: bool,
    ) -> io::Result<Vec<StoredRecord>> {
        if from > to || limit == 0 || limit > MAX_WINDOW_RECORDS {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid taskstate window or limit (1..=10000)",
            ));
        }
        let header = read_header(&self.file)?;
        if header.identity != self.header.identity {
            return Err(invalid("taskstate identity changed while reading"));
        }
        let mut records = Vec::new();
        records
            .try_reserve(limit.min(usize::try_from(header.retained()).unwrap_or(usize::MAX)))
            .map_err(|_| io::Error::other("taskstate window allocation failed"))?;
        let first = header.write_seq.saturating_sub(header.capacity) + 1;
        let mut sequence = first;
        while sequence <= header.write_seq {
            let slot = (sequence - 1) % header.capacity;
            let block = slot / BLOCK_SLOTS;
            let block_end_slot = ((block + 1) * BLOCK_SLOTS).min(header.capacity);
            let block_end_seq = sequence
                .saturating_add(block_end_slot - slot - 1)
                .min(header.write_seq);
            let index = read_index(&self.file, block)?;
            if wallclock
                && index.sequence >= block_end_seq
                && index.sequence <= header.write_seq
                && (index.min_start > to || index.max_end < from)
            {
                sequence = block_end_seq + 1;
                continue;
            }
            while sequence <= block_end_seq {
                let stored = read_slot(&self.file, &header, sequence)?;
                let (start, end) = if wallclock {
                    stored
                        .record
                        .wallclock_ns(stored.offset_ns)
                        .ok_or_else(|| invalid("taskstate wallclock overflow"))?
                } else {
                    (stored.record.start_ns, stored.record.end_ns)
                };
                if start <= to
                    && end >= from
                    && pid.is_none_or(|pid| pid == stored.record.tgid)
                    && tid.is_none_or(|tid| tid == stored.record.tid)
                {
                    if records.len() == limit {
                        return Err(io::Error::other(
                            "taskstate query exceeds record budget; narrow the time window or increase the limit",
                        ));
                    }
                    records.push(stored);
                }
                sequence += 1;
            }
        }
        Ok(records)
    }
}

fn read_header(file: &File) -> io::Result<Header> {
    let size = file.metadata()?.len();
    let mut selected: Option<Header> = None;
    for offset in [0, HEADER_SIZE as u64] {
        let mut bytes = [0; HEADER_SIZE];
        file.read_exact_at(&mut bytes, offset)?;
        if checksum(&bytes[..HEADER_SIZE - 8])
            != u64::from_le_bytes(bytes[HEADER_SIZE - 8..].try_into().unwrap())
        {
            continue;
        }
        let header = Header::decode(&bytes, size)?;
        if selected.is_none_or(|old| old.revision < header.revision) {
            selected = Some(header);
        }
    }
    selected.ok_or_else(|| invalid("taskstate header is corrupt or unpublished"))
}

fn read_index(file: &File, block: u64) -> io::Result<Index> {
    let mut bytes = [0; INDEX_SIZE as usize];
    file.read_exact_at(&mut bytes, HEADER_REGION + block * INDEX_SIZE)?;
    if bytes == [0; INDEX_SIZE as usize] {
        return Ok(Index::default());
    }
    if checksum(&bytes[..24]) != u64::from_le_bytes(bytes[24..].try_into().unwrap()) {
        return Err(invalid("taskstate block index checksum mismatch"));
    }
    let mut input = Decoder::new(&bytes);
    let index = Index {
        min_start: input.u64(),
        max_end: input.u64(),
        sequence: input.u64(),
    };
    if index.min_start > index.max_end || index.sequence == 0 {
        return Err(invalid("invalid taskstate block index"));
    }
    Ok(index)
}

fn rebuild_index(file: &File, header: &Header, block: u64) -> io::Result<Index> {
    let first = header.write_seq.saturating_sub(header.capacity) + 1;
    let first_slot = (first - 1) % header.capacity;
    let mut index = Index::default();
    for slot in block * BLOCK_SLOTS..((block + 1) * BLOCK_SLOTS).min(header.capacity) {
        let delta = (slot + header.capacity - first_slot) % header.capacity;
        let Some(sequence) = first
            .checked_add(delta)
            .filter(|&seq| seq <= header.write_seq)
        else {
            continue;
        };
        let stored = read_slot(file, header, sequence).map_err(|error| {
            if error.kind() == ErrorKind::WouldBlock {
                invalid(
                    "unpublished write overwrote retained taskstate data; cannot safely recover",
                )
            } else {
                error
            }
        })?;
        let (start, end) = stored
            .record
            .wallclock_ns(stored.offset_ns)
            .ok_or_else(|| invalid("taskstate wallclock overflow"))?;
        index.include(start, end, index.sequence.max(sequence));
    }
    file.write_all_at(&index.encode(), HEADER_REGION + block * INDEX_SIZE)?;
    Ok(index)
}

fn read_slot(file: &File, header: &Header, sequence: u64) -> io::Result<StoredRecord> {
    let offset = header.slot_offset(sequence);
    let record_offset = header.record_offset();
    let checksum_offset = record_offset + RECORD_SIZE;
    let commit_offset = checksum_offset + 8;
    let mut before = [0; 8];
    file.read_exact_at(&mut before, offset + commit_offset as u64)?;
    let mut buffer = [0; SLOT_SIZE_V2 as usize];
    let bytes = &mut buffer[..header.slot_size() as usize];
    file.read_exact_at(bytes, offset)?;
    let mut after = [0; 8];
    file.read_exact_at(&mut after, offset + commit_offset as u64)?;
    if before != after
        || before != sequence.to_le_bytes()
        || bytes[..8] != sequence.to_le_bytes()
        || bytes[commit_offset..commit_offset + 8] != before
    {
        return Err(io::Error::new(
            ErrorKind::WouldBlock,
            "taskstate slot is unpublished or overwritten while reading",
        ));
    }
    if checksum(&bytes[..checksum_offset])
        != u64::from_le_bytes(bytes[checksum_offset..commit_offset].try_into().unwrap())
        || bytes[commit_offset + 8..].iter().any(|&byte| byte != 0)
    {
        return Err(invalid("taskstate slot checksum or padding mismatch"));
    }
    let stored = StoredRecord {
        sequence,
        offset_ns: i64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        clock_ticks: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        session_start_wallclock_ns: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        record: Record::decode_version(&bytes[record_offset..checksum_offset], header.version)?,
        observed: (header.version == 2)
            .then(|| ObservedIdentity::decode(&bytes[RECORD_OFFSET..record_offset])),
    };
    if let Some(identity) = stored.observed {
        identity.validate(&stored.record)?;
    }
    if stored.clock_ticks == 0
        || stored.session_start_wallclock_ns == 0
        || stored.record.wallclock_ns(stored.offset_ns).is_none()
    {
        return Err(invalid("invalid taskstate slot session identity"));
    }
    Ok(stored)
}

fn layout_capacity(size: u64, slot_size: u64) -> io::Result<u64> {
    if size > i64::MAX as u64 || size < HEADER_REGION + INDEX_SIZE + slot_size {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "taskstate capacity cannot hold a header, index and slot",
        ));
    }
    let remaining = size - HEADER_REGION;
    let mut capacity = remaining / slot_size;
    while capacity > 0 {
        let index_bytes = capacity
            .div_ceil(BLOCK_SLOTS)
            .checked_mul(INDEX_SIZE)
            .ok_or_else(|| invalid("taskstate layout overflow"))?;
        if capacity
            .checked_mul(slot_size)
            .and_then(|slots| slots.checked_add(index_bytes))
            .is_some_and(|used| used <= remaining)
        {
            return Ok(capacity);
        }
        capacity -= (index_bytes / slot_size).max(1);
    }
    Err(invalid("invalid taskstate layout"))
}

fn check_file(file: &File, writable: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(invalid(
            "taskstate path must be a regular, non-hardlinked file",
        ));
    }
    if writable && (metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "taskstate writer requires an owner-only file owned by this user",
        ));
    }
    Ok(())
}

#[cfg(test)]
fn monotonic_ns() -> io::Result<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if time.tv_sec < 0 || !(0..1_000_000_000).contains(&time.tv_nsec) {
        return Err(invalid("invalid monotonic clock"));
    }
    (time.tv_sec as u64)
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_add(time.tv_nsec as u64))
        .ok_or_else(|| invalid("monotonic clock overflow"))
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ *byte as u64).wrapping_mul(0x100000001b3)
    })
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

struct Encoder<'a> {
    bytes: &'a mut [u8],
    position: usize,
}
impl<'a> Encoder<'a> {
    fn new(bytes: &'a mut [u8]) -> Self {
        Self { bytes, position: 0 }
    }
    fn bytes(&mut self, value: &[u8]) {
        self.bytes[self.position..self.position + value.len()].copy_from_slice(value);
        self.position += value.len();
    }
    fn u32(&mut self, value: u32) {
        self.bytes(&value.to_le_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }
}
struct Decoder<'a> {
    bytes: &'a [u8],
    position: usize,
}
impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }
    fn bytes(&mut self, length: usize) -> &'a [u8] {
        let value = &self.bytes[self.position..self.position + length];
        self.position += length;
        value
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes(4).try_into().unwrap())
    }
    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.bytes(8).try_into().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn identity() -> Identity {
        Identity {
            boot_id: [1; 16],
            pairing: Pairing {
                pmu_creation_ns: 12,
                pmu_version: 13,
                pmu_file_size: 1_000_000,
                pmu_ring_stride: 100_000,
                pmu_num_nodes: 2,
                pmu_sample_type: 7,
            },
        }
    }

    fn record(start_ns: u64, end_ns: u64) -> Record {
        Record {
            start_ns,
            end_ns,
            tgid: 123,
            tid: 124,
            state: STATE_SLEEP,
            ..Default::default()
        }
    }

    fn size(capacity: u64) -> u64 {
        HEADER_REGION + capacity.div_ceil(BLOCK_SLOTS) * INDEX_SIZE + capacity * SLOT_SIZE
    }

    fn open_writer(path: &Path, capacity: u64) -> Writer {
        let mut writer = Writer::create_or_open(path, size(capacity), identity()).unwrap();
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        writer.begin_session(100_000, 1, ticks).unwrap();
        writer
    }

    fn size_v2(capacity: u64) -> u64 {
        HEADER_REGION + capacity.div_ceil(BLOCK_SLOTS) * INDEX_SIZE + capacity * SLOT_SIZE_V2
    }

    fn observed() -> ObservedIdentity {
        ObservedIdentity {
            thread_generation: 11,
            process_generation: 12,
            start_ticks: 13,
            confirmed_ns: 100_014,
            source: SOURCE_PROC,
            flags: IDENTITY_UNCERTAIN,
        }
    }

    fn open_v2_writer(path: &Path, capacity: u64) -> Writer {
        let mut writer = Writer::create_v2(path, size_v2(capacity), identity()).unwrap();
        writer.begin_session(100_000, 1, 100).unwrap();
        writer
    }

    #[test]
    fn v2_codec_and_self_contained_slot() {
        assert_eq!(std::mem::size_of::<ObservedIdentity>(), 40);
        let identity = observed();
        assert_eq!(ObservedIdentity::decode(&identity.encode()), identity);
        assert_eq!(
            &identity.encode()[24..32],
            &identity.confirmed_ns.to_le_bytes()
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = Writer::open(
            &path,
            size_v2(3),
            self::identity().pairing,
            self::identity().boot_id,
        )
        .unwrap();
        assert_eq!(writer.header.version, 2);
        assert_eq!(writer.header.record_offset(), 72);
        writer.begin_session(100_000, 1, 100).unwrap();
        let mut event = record(10, 20);
        event.kernel_result = 16_383;
        event.user_result = 7;
        event.kernel_stack[0] = 0x1234;
        writer.append_observed(&event, identity).unwrap();
        let mut raw = [0; SLOT_SIZE_V2 as usize];
        writer
            .file
            .read_exact_at(&mut raw, writer.header.slot_offset(1))
            .unwrap();
        assert_eq!(&raw[32..72], &identity.encode());
        assert_eq!(&raw[72..680], &event.encode());
        assert_eq!(&raw[88..104], &[0; 16]);
        let reader = Reader::open(&path).unwrap();
        let stored = reader
            .read_wallclock_window(100_010, 100_020, None, None, 1)
            .unwrap()
            .remove(0);
        assert_eq!(stored.record, event);
        assert_eq!(stored.observed, Some(identity));
        assert_eq!(stored.offset_ns, 100_000);
        assert_eq!(stored.clock_ticks, 100);
        assert_eq!(stored.session_start_wallclock_ns, 1);
    }

    #[test]
    fn v2_invalid_identity_or_record_does_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_v2_writer(&path, 3);
        let before = std::fs::read(&path).unwrap();
        for bad in [
            ObservedIdentity {
                thread_generation: 0,
                ..observed()
            },
            ObservedIdentity {
                process_generation: 0,
                ..observed()
            },
            ObservedIdentity {
                confirmed_ns: 0,
                ..observed()
            },
            ObservedIdentity {
                source: 0,
                ..observed()
            },
            ObservedIdentity {
                source: 4,
                ..observed()
            },
            ObservedIdentity {
                flags: 2,
                ..observed()
            },
        ] {
            assert!(writer.append_observed(&record(1, 2), bad).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        for event in [
            Record {
                task_start_ns: 1,
                ..record(1, 2)
            },
            Record {
                process_start_ns: 1,
                ..record(1, 2)
            },
            Record {
                kernel_result: 16_384,
                ..record(1, 2)
            },
            Record {
                user_result: 16_384,
                ..record(1, 2)
            },
            Record {
                state: 0,
                ..record(1, 2)
            },
            Record {
                pad: 1,
                ..record(1, 2)
            },
            Record {
                pad_end: 1,
                ..record(1, 2)
            },
            record(2, 1),
        ] {
            assert!(writer.append_observed(&event, observed()).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        assert!(writer.append(&record(1, 2)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn v1_reader_preserves_birth_and_v2_reuse_refuses_before_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_writer(&path, 3);
        let mut event = record(10, 20);
        event.task_start_ns = 7;
        event.process_start_ns = 8;
        writer.append(&event).unwrap();
        writer.finish(LossCounts::default()).unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header.version, 1);
        let stored = reader.read_window(0, 30, None, None, 1).unwrap().remove(0);
        assert_eq!(stored.record, event);
        assert_eq!(stored.observed, None);
        writer.file.write_all_at(&[0xff], HEADER_REGION).unwrap();
        drop(writer);
        let before = std::fs::read(&path).unwrap();
        let error = Writer::create_v2(&path, size(3), identity()).err().unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(
            error
                .to_string()
                .contains("v1 is read-only; choose a new path")
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(Reader::open(&path).is_ok());
        let minimum = dir.path().join("minimum");
        drop(Writer::create_or_open(&minimum, size(1), identity()).unwrap());
        let before = std::fs::read(&minimum).unwrap();
        let error = Writer::create_v2(&minimum, size(1), identity())
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("v1 is read-only; choose a new path")
        );
        assert_eq!(std::fs::read(&minimum).unwrap(), before);
    }

    #[test]
    fn v2_reuse_overwrite_and_loss_preserve_session_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_v2_writer(&path, 3);
        writer.append_observed(&record(10, 20), observed()).unwrap();
        writer
            .finish(LossCounts {
                ringbuf_lost: 2,
                ..Default::default()
            })
            .unwrap();
        drop(writer);
        let mut writer = Writer::create_v2(&path, size_v2(3), identity()).unwrap();
        writer.begin_session(200_000, 2, 100).unwrap();
        let current = ObservedIdentity {
            thread_generation: 21,
            process_generation: 22,
            start_ticks: 0,
            confirmed_ns: 200_030,
            source: SOURCE_CURRENT,
            flags: 0,
        };
        writer.append_observed(&record(30, 40), current).unwrap();
        let stored = Reader::open(&path)
            .unwrap()
            .read_window(0, 50, None, None, 3)
            .unwrap();
        assert_eq!(stored[0].observed, Some(observed()));
        assert_eq!(stored[0].offset_ns, 100_000);
        assert_eq!(stored[0].session_start_wallclock_ns, 1);
        assert_eq!(stored[1].observed, Some(current));
        assert_eq!(stored[1].offset_ns, 200_000);
        assert_eq!(stored[1].session_start_wallclock_ns, 2);
        for n in 3..=6 {
            writer
                .append_observed(&record(n * 10, n * 10 + 5), current)
                .unwrap();
        }
        writer
            .finish(LossCounts {
                ringbuf_lost: 3,
                ..Default::default()
            })
            .unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header.version, 2);
        assert_eq!(reader.header.overwritten, 3);
        assert_eq!(reader.header.loss.ringbuf_lost, 5);
        assert_eq!(
            reader
                .read_window(0, 100, None, None, 3)
                .unwrap()
                .iter()
                .map(|stored| stored.sequence)
                .collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size_v2(3));
    }

    #[test]
    fn v2_index_recovery_and_unpublished_overwrite_fail_closed() {
        for published in [0u64, 1, 127, 128, 129, 207] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("data");
            let mut writer = open_v2_writer(&path, 130);
            for n in 1..=published {
                writer
                    .append_observed(&record(n * 10, n * 10 + 5), observed())
                    .unwrap();
            }
            let mut headers = [0; HEADER_SIZE * 2];
            writer.file.read_exact_at(&mut headers, 0).unwrap();
            writer
                .append_observed(&record(9000, 9010), observed())
                .unwrap();
            writer.file.write_all_at(&headers, 0).unwrap();
            drop(writer);
            let before = std::fs::read(&path).unwrap();
            let reopened = Writer::create_v2(&path, size_v2(130), identity());
            if published >= 130 {
                assert!(
                    reopened
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("overwrote retained")
                );
                assert_eq!(std::fs::read(&path).unwrap(), before);
            } else {
                let writer = reopened.unwrap();
                assert_eq!(writer.header.write_seq, published);
                let stored = Reader::open(&path)
                    .unwrap()
                    .read_window(0, u64::MAX, None, None, 130)
                    .unwrap();
                assert_eq!(stored.len(), published as usize);
                assert!(stored.iter().all(|item| item.observed == Some(observed())));
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_v2_writer(&path, 130);
        for n in 1..=207 {
            writer
                .append_observed(&record(n * 10, n * 10 + 5), observed())
                .unwrap();
        }
        let expected = Reader::open(&path)
            .unwrap()
            .read_window(0, u64::MAX, None, None, 130)
            .unwrap();
        writer.file.write_all_at(&[0xff], HEADER_REGION).unwrap();
        drop(writer);
        let _writer = Writer::create_v2(&path, size_v2(130), identity()).unwrap();
        assert_eq!(
            Reader::open(&path)
                .unwrap()
                .read_wallclock_window(0, u64::MAX, None, None, 130)
                .unwrap(),
            expected
        );
    }

    #[test]
    fn v2_reader_validates_identity_even_with_valid_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_v2_writer(&path, 3);
        writer.append_observed(&record(10, 20), observed()).unwrap();
        let offset = writer.header.slot_offset(1);
        let mut original = [0; SLOT_SIZE_V2 as usize];
        writer.file.read_exact_at(&mut original, offset).unwrap();
        for field in [32usize, 40, 56, 64, 68, 88, 96] {
            let mut raw = original;
            if field == 64 || field == 68 || field == 88 || field == 96 {
                raw[field] = 4;
            } else {
                raw[field..field + 8].fill(0);
            }
            let sum = checksum(&raw[..680]);
            raw[680..688].copy_from_slice(&sum.to_le_bytes());
            writer.file.write_all_at(&raw, offset).unwrap();
            assert_eq!(
                Reader::open(&path)
                    .unwrap()
                    .read_window(0, 30, None, None, 1)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn abi_and_codec() {
        assert_eq!(std::mem::size_of::<Record>(), RECORD_SIZE);
        assert_eq!(std::mem::offset_of!(Record, pad), 68);
        assert_eq!(std::mem::offset_of!(Record, comm), 72);
        assert_eq!(std::mem::offset_of!(Record, kernel_stack), 88);
        assert_eq!(std::mem::offset_of!(Record, user_stack), 344);
        assert_eq!(std::mem::offset_of!(Record, pad_end), 600);
        let mut original = record(10, 30);
        original.task_start_ns = 0x0102030405060708;
        original.process_start_ns = 0x1112131415161718;
        original.kernel_result = -14;
        original.user_result = 256;
        original.flags = FLAG_KERNEL_ERROR | FLAG_USER_TRUNCATED | FLAG_INCOMPLETE;
        original.kernel_stack = std::array::from_fn(|index| 0x0102030405060708 + index as u64);
        original.user_stack = std::array::from_fn(|index| 0x1112131415161718 + index as u64);
        original.comm.copy_from_slice(b"123456789abcdefg");
        let bytes = original.encode();
        assert_eq!(Record::decode(&bytes).unwrap(), original);
        assert_eq!(&bytes[..8], &10u64.to_le_bytes());
        assert_eq!(&bytes[16..24], &original.task_start_ns.to_le_bytes());
        assert_eq!(&bytes[60..64], &(-14i32).to_le_bytes());
        assert_eq!(&bytes[64..68], &256i32.to_le_bytes());
        assert_eq!(&bytes[68..72], &[0; 4]);
        assert_eq!(&bytes[72..88], &original.comm);
        assert_eq!(&bytes[88..96], &original.kernel_stack[0].to_le_bytes());
        assert_eq!(&bytes[336..344], &original.kernel_stack[31].to_le_bytes());
        assert_eq!(&bytes[344..352], &original.user_stack[0].to_le_bytes());
        assert_eq!(&bytes[592..600], &original.user_stack[31].to_le_bytes());
        assert_eq!(&bytes[600..608], &[0; 8]);
        for offset in [68, 600] {
            let mut corrupt = bytes;
            corrupt[offset] = 1;
            assert!(Record::decode(&corrupt).is_err());
        }
        let defaults = Record::default().encode();
        assert!(defaults[..48].iter().all(|&byte| byte == 0));
        assert!(defaults[48..60].iter().all(|&byte| byte == 0xff));
        assert!(defaults[60..].iter().all(|&byte| byte == 0));
    }

    #[test]
    fn empty_windows_are_valid_before_and_after_begin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = Writer::create_or_open(&path, size(3), identity()).unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header().write_seq, 0);
        assert_eq!(reader.header().offset_ns, 0);
        assert_eq!(reader.header().clock_ticks, 0);
        assert_eq!(reader.header().session_start_wallclock_ns, 0);
        assert!(
            reader
                .read_wallclock_window(0, u64::MAX, None, None, 1)
                .unwrap()
                .is_empty()
        );
        assert!(
            reader
                .read_window(0, u64::MAX, None, None, 1)
                .unwrap()
                .is_empty()
        );
        assert!(writer.append(&record(10, 20)).is_err());
        writer.begin_session(100_000, 1, 100).unwrap();
        assert!(
            reader
                .read_wallclock_window(0, u64::MAX, None, None, 1)
                .unwrap()
                .is_empty()
        );
        writer.finish(LossCounts::default()).unwrap();
        assert!(
            Reader::open(&path)
                .unwrap()
                .read_wallclock_window(0, u64::MAX, None, None, 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ring_overwrites_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_writer(&path, 3);
        for n in 1..=6 {
            writer.append(&record(n * 10, n * 10 + 5)).unwrap();
        }
        writer
            .finish(LossCounts::from_counters([3, 2, 4, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header().write_seq, 6);
        assert_eq!(reader.header().overwritten, 3);
        assert_eq!(reader.header().loss.ringbuf_lost, 2);
        let records = reader.read_window(0, 100, None, None, 10).unwrap();
        assert_eq!(
            records.iter().map(|item| item.sequence).collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        assert_eq!(
            reader
                .read_window(40, 45, Some(123), Some(124), 1)
                .unwrap()
                .len(),
            1
        );
        assert!(reader.read_window(0, 100, Some(123), Some(124), 1).is_err());
        assert!(
            reader
                .read_window(0, 100, Some(999), None, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            reader
                .read_window(0, 100, None, None, MAX_WINDOW_RECORDS + 1)
                .is_err()
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size(3));
    }

    #[test]
    fn mixed_generation_block_index_matches_full_scan() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_writer(&path, 260);
        for sequence in 1..=260 {
            let event = if sequence == 101 {
                record(1, 90_000)
            } else {
                record(sequence * 10, sequence * 10 + 5)
            };
            writer.append(&event).unwrap();
        }
        for stage in [70u64, 58, 132, 77] {
            for _ in 0..stage {
                let sequence = writer.header.write_seq + 1;
                writer
                    .append(&record(sequence * 10, sequence * 10 + 5))
                    .unwrap();
            }
            let reader = Reader::open(&path).unwrap();
            let full = reader.read_window(0, u64::MAX, None, None, 260).unwrap();
            for (from, to) in [
                (100_700, 101_280),
                (100_001, 180_000),
                (150_000, 150_001),
                (102_500, 104_000),
                (106_000, 106_100),
                (1, 2),
            ] {
                let expected: Vec<_> = full
                    .iter()
                    .filter(|stored| {
                        let (start, end) = stored.record.wallclock_ns(stored.offset_ns).unwrap();
                        start <= to && end >= from
                    })
                    .cloned()
                    .collect();
                let found = reader
                    .read_wallclock_window(from, to, None, None, 260)
                    .unwrap();
                assert_eq!(
                    found, expected,
                    "sequence={}, window={from}..{to}",
                    writer.header.write_seq
                );
            }
            if writer.header.write_seq == 330 {
                assert_eq!(
                    reader
                        .read_wallclock_window(150_000, 150_001, None, None, 1)
                        .unwrap()[0]
                        .sequence,
                    101
                );
            }
            if writer.header.write_seq >= 388 {
                assert!(
                    reader
                        .read_wallclock_window(150_000, 150_001, None, None, 1)
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn long_interval_before_window_and_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        {
            let mut writer = open_writer(&path, 260);
            writer.append(&record(1, 10_000)).unwrap();
            for n in 1..=130 {
                writer.append(&record(n * 10, n * 10 + 2)).unwrap();
            }
            writer.finish(LossCounts::default()).unwrap();
        }
        let mut writer = open_writer(&path, 260);
        writer.append(&record(1500, 1600)).unwrap();
        let reader = Reader::open(&path).unwrap();
        let found = reader.read_window(5000, 6000, None, None, 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].record.start_ns, 1);
        assert!(found[0].record.wallclock_ns(found[0].offset_ns).is_some());
        let mut wrong = identity().pairing;
        wrong.pmu_creation_ns += 1;
        assert!(reader.validate_pairing(wrong).is_err());
    }

    #[test]
    fn wallclock_window_uses_each_session_offset_and_rebuilds_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as u64;
        {
            let mut writer = Writer::create_or_open(&path, size(130), identity()).unwrap();
            writer.begin_session(100_000, 1, ticks).unwrap();
            writer.append(&record(1, 10_000)).unwrap();
            for n in 1..=128 {
                writer.append(&record(n * 10, n * 10 + 2)).unwrap();
            }
            writer.finish(LossCounts::default()).unwrap();
        }
        let mut writer = Writer::create_or_open(&path, size(130), identity()).unwrap();
        writer.begin_session(200_000, 2, ticks).unwrap();
        writer.append(&record(1500, 1600)).unwrap();
        let reader = Reader::open(&path).unwrap();
        let old = reader
            .read_wallclock_window(105_000, 106_000, None, None, 1)
            .unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].offset_ns, 100_000);
        assert_eq!(old[0].clock_ticks, ticks);
        let new = reader
            .read_wallclock_window(201_500, 201_600, None, None, 1)
            .unwrap();
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].offset_ns, 200_000);
        for n in 0..128 {
            writer.append(&record(5000 + n, 5000 + n)).unwrap();
        }
        let reader = Reader::open(&path).unwrap();
        assert!(
            reader
                .read_wallclock_window(105_000, 106_000, None, None, 1)
                .unwrap()
                .is_empty()
        );
        assert!(
            reader
                .read_wallclock_window(205_000, 205_128, None, None, 1)
                .is_err()
        );
        assert_eq!(
            reader
                .read_wallclock_window(205_000, 205_128, None, None, 128)
                .unwrap()
                .len(),
            128
        );
    }

    #[test]
    fn session_finish_uses_frozen_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_v2_writer(&path, 3);
        writer.append_observed(&record(10, 20), observed()).unwrap();
        let loss = LossCounts {
            ringbuf_lost: 2,
            ..Default::default()
        };
        writer.finish_at(loss, 50).unwrap();
        writer.finish_at(LossCounts::default(), 100).unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header().session_end_wallclock_ns, 100_050);
        assert_eq!(reader.header().loss, loss);
        assert!(writer.append_observed(&record(30, 40), observed()).is_err());

        let path = dir.path().join("invalid");
        let mut writer = open_v2_writer(&path, 3);
        writer.header.offset_ns = -100;
        assert!(writer.finish_at(loss, 50).is_err());
        assert_eq!(writer.header.session_end_wallclock_ns, 0);
        assert_eq!(writer.header.loss, LossCounts::default());
        writer.header.offset_ns = 0;
        writer.header.session_start_wallclock_ns = 100;
        assert!(writer.finish_at(loss, 50).is_err());
        assert_eq!(writer.header.session_end_wallclock_ns, 0);
    }

    #[test]
    fn checkpoint_counts_are_session_cumulative() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_writer(&path, 3);
        writer.append(&record(10, 20)).unwrap();
        let loss = LossCounts {
            decode_errors: 3,
            write_errors: 4,
            ..LossCounts::from_counters([0, 2, 0, 0, 0, 0, 0, 0, 0])
        };
        writer.checkpoint(loss).unwrap();
        writer.checkpoint(loss).unwrap();
        assert_eq!(Reader::open(&path).unwrap().header().loss, loss);
        writer.finish(loss).unwrap();
        writer.finish(loss).unwrap();
        let ticks = writer.header.clock_ticks;
        drop(writer);
        let mut writer = Writer::create_or_open(&path, size(3), identity()).unwrap();
        assert!(writer.append(&record(30, 40)).is_err());
        writer.begin_session(200_000, 2, ticks).unwrap();
        assert!(writer.begin_session(200_000, 3, ticks).is_err());
        writer.append(&record(30, 40)).unwrap();
        let next_loss = LossCounts {
            decode_errors: 2,
            write_errors: 1,
            ..LossCounts::from_counters([0, 1, 0, 0, 0, 0, 0, 0, 0])
        };
        writer.checkpoint(next_loss).unwrap();
        writer.finish(next_loss).unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header().loss.ringbuf_lost, 3);
        assert_eq!(reader.header().loss.decode_errors, 5);
        assert_eq!(reader.header().loss.write_errors, 5);
        let records = reader.read_window(0, 100, None, None, 3).unwrap();
        assert_eq!(records[0].offset_ns, 100_000);
        assert_eq!(records[1].offset_ns, 200_000);
        assert_eq!(records[0].session_start_wallclock_ns, 1);
        assert_eq!(records[1].session_start_wallclock_ns, 2);
    }

    #[test]
    fn reopening_without_finish_preserves_unclean_session_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_writer(&path, 3);
        let ticks = writer.header.clock_ticks;
        assert_eq!(writer.header.unclean_sessions, 0);
        writer.append(&record(10, 20)).unwrap();
        drop(writer);
        let mut writer = Writer::create_or_open(&path, size(3), identity()).unwrap();
        assert_eq!(writer.header.unclean_sessions, 0);
        writer.begin_session(200_000, 2, ticks).unwrap();
        assert_eq!(writer.header.unclean_sessions, 1);
        writer.checkpoint(LossCounts::default()).unwrap();
        writer.checkpoint(LossCounts::default()).unwrap();
        assert_eq!(Reader::open(&path).unwrap().header().unclean_sessions, 1);
        writer.append(&record(30, 40)).unwrap();
        writer.finish(LossCounts::default()).unwrap();
        drop(writer);
        let mut writer = Writer::create_or_open(&path, size(3), identity()).unwrap();
        writer.begin_session(300_000, 3, ticks).unwrap();
        assert_eq!(writer.header.unclean_sessions, 1);
        drop(writer);
        let mut writer = Writer::create_or_open(&path, size(3), identity()).unwrap();
        writer.begin_session(400_000, 4, ticks).unwrap();
        assert_eq!(writer.header.unclean_sessions, 2);
        writer.finish(LossCounts::default()).unwrap();
        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header().unclean_sessions, 2);
        let records = reader.read_window(0, 100, None, None, 3).unwrap();
        assert_eq!(records[0].session_start_wallclock_ns, 1);
        assert_eq!(records[1].session_start_wallclock_ns, 2);
    }

    #[test]
    fn unpublished_index_recovers_from_published_header() {
        for published in [0u64, 1, 127, 128, 129] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("data");
            let mut writer = open_writer(&path, 130);
            let ticks = writer.header.clock_ticks;
            for sequence in 1..=published {
                writer
                    .append(&record(sequence * 10, sequence * 10 + 5))
                    .unwrap();
            }
            let mut published_headers = [0; HEADER_SIZE * 2];
            writer
                .file
                .read_exact_at(&mut published_headers, 0)
                .unwrap();
            writer.append(&record(9000, 9010)).unwrap();
            writer.file.write_all_at(&published_headers, 0).unwrap();
            drop(writer);
            let mut writer = Writer::create_or_open(&path, size(130), identity()).unwrap();
            assert_eq!(writer.header.write_seq, published);
            if published == 0 {
                let mut raw = [1; INDEX_SIZE as usize];
                writer.file.read_exact_at(&mut raw, HEADER_REGION).unwrap();
                assert_eq!(raw, [0; INDEX_SIZE as usize]);
                assert_eq!(read_index(&writer.file, 0).unwrap().sequence, 0);
                drop(writer);
                writer = Writer::create_or_open(&path, size(130), identity()).unwrap();
                writer.file.read_exact_at(&mut raw, HEADER_REGION).unwrap();
                assert_eq!(raw, [0; INDEX_SIZE as usize]);
            }
            let reader = Reader::open(&path).unwrap();
            let retained = reader
                .read_wallclock_window(100_000, 109_999, None, None, 130)
                .unwrap();
            assert_eq!(retained.len(), published as usize);
            assert!(retained.iter().all(|stored| stored.record.start_ns != 9000));
            writer.begin_session(200_000, 2, ticks).unwrap();
            writer.append(&record(9100, 9110)).unwrap();
            writer.finish(LossCounts::default()).unwrap();
            drop(writer);
            let reader = Reader::open(&path).unwrap();
            assert_eq!(reader.header().write_seq, published + 1);
            assert_eq!(
                reader
                    .read_wallclock_window(209_100, 209_110, None, None, 1)
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[test]
    fn torn_index_rebuilds_without_changing_retained_slots() {
        for published in [130u64, 207, 337] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("data");
            let mut writer = open_writer(&path, 130);
            for sequence in 1..=published {
                writer
                    .append(&record(sequence * 10, sequence * 10 + 5))
                    .unwrap();
            }
            writer.finish(LossCounts::default()).unwrap();
            let expected = Reader::open(&path)
                .unwrap()
                .read_window(0, u64::MAX, None, None, 130)
                .unwrap();
            writer.file.write_all_at(&[0xff], HEADER_REGION).unwrap();
            drop(writer);
            let writer = Writer::create_or_open(&path, size(130), identity()).unwrap();
            let reader = Reader::open(&path).unwrap();
            let restored = reader
                .read_wallclock_window(0, u64::MAX, None, None, 130)
                .unwrap();
            assert_eq!(restored, expected);
            assert_eq!(writer.header.write_seq, published);
            if published > 130 {
                let overwritten_end = (published - 130) * 10 + 100_005;
                assert!(
                    reader
                        .read_wallclock_window(0, overwritten_end, None, None, 130)
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn unpublished_overwrite_of_retained_slot_fails_closed() {
        for restore_old_index in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("data");
            let mut writer = open_writer(&path, 3);
            for sequence in 1..=3 {
                writer
                    .append(&record(sequence * 10, sequence * 10 + 5))
                    .unwrap();
            }
            let mut published_headers = [0; HEADER_SIZE * 2];
            writer
                .file
                .read_exact_at(&mut published_headers, 0)
                .unwrap();
            let mut old_index = [0; INDEX_SIZE as usize];
            writer
                .file
                .read_exact_at(&mut old_index, HEADER_REGION)
                .unwrap();
            writer.append(&record(40, 45)).unwrap();
            writer.file.write_all_at(&published_headers, 0).unwrap();
            if restore_old_index {
                writer.file.write_all_at(&old_index, HEADER_REGION).unwrap();
            }
            drop(writer);
            let before = std::fs::read(&path).unwrap();
            let error = Writer::create_or_open(&path, size(3), identity())
                .err()
                .unwrap();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(
                error
                    .to_string()
                    .contains("overwrote retained taskstate data")
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn unsafe_paths_and_identity_are_rejected_without_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        std::fs::write(&path, b"do not truncate").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Writer::create_or_open(&path, size(3), identity()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"do not truncate");
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(Writer::create_or_open(&link, size(3), identity()).is_err());
        let valid = dir.path().join("valid");
        {
            let _writer = Writer::create_or_open(&valid, size(3), identity()).unwrap();
            // No writer lock: a second handle is allowed. Single-writer is
            // guaranteed by the daemon's single instance and unique filename.
            assert!(Writer::create_or_open(&valid, size(3), identity()).is_ok());
        }
        let mut other = identity();
        other.boot_id = [2; 16];
        assert!(Writer::create_or_open(&valid, size(3), other).is_err());
        assert_eq!(Reader::open(&valid).unwrap().header().identity, identity());
    }

    #[test]
    fn corrupt_slot_and_headers_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_writer(&path, 3);
        writer.append(&record(1, 2)).unwrap();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(&[0xff], writer.header.slot_offset(1) + 16)
            .unwrap();
        assert!(
            Reader::open(&path)
                .unwrap()
                .read_window(0, 10, None, None, 10)
                .is_err()
        );
        file.write_all_at(&[0; HEADER_SIZE * 2], 0).unwrap();
        assert!(Reader::open(&path).is_err());
    }

    #[test]
    #[ignore = "taskstate positioned-I/O microbenchmark"]
    fn append_and_window_microbench() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = Writer::create_or_open(&path, 64 * 1024 * 1024, identity()).unwrap();
        writer.begin_session(100_000, 1, 100).unwrap();
        let mut event = record(1, 2);
        event.kernel_result = (MAX_STACK * 8) as i32;
        event.user_result = (MAX_STACK * 8) as i32;
        event.flags = FLAG_KERNEL_TRUNCATED | FLAG_USER_TRUNCATED;
        event.kernel_stack.fill(0x1234);
        event.user_stack.fill(0x5678);
        let count = 10_000u64;
        let started = std::time::Instant::now();
        for sequence in 0..count {
            event.start_ns = sequence * 10;
            event.end_ns = event.start_ns + 5;
            writer.append(&event).unwrap();
        }
        let append_elapsed = started.elapsed();
        let started = std::time::Instant::now();
        writer.finish(LossCounts::default()).unwrap();
        let finish_elapsed = started.elapsed();
        let reader = Reader::open(&path).unwrap();
        let started = std::time::Instant::now();
        let found = reader
            .read_wallclock_window(150_000, 150_500, None, None, 100)
            .unwrap();
        let query_elapsed = started.elapsed();
        assert_eq!(found.len(), 51);
        assert_eq!(writer.header.write_seq, count);
        eprintln!(
            "taskstate append: {:.3} us/record, {:.0} records/s; finish fsync: {:?}; indexed 51-record window: {:?}; slot={}B, index={}B",
            append_elapsed.as_secs_f64() * 1_000_000.0 / count as f64,
            count as f64 / append_elapsed.as_secs_f64(),
            finish_elapsed,
            query_elapsed,
            SLOT_SIZE,
            writer.indexes.len() * std::mem::size_of::<Index>()
        );
    }

    #[test]
    fn unpublished_and_invalid_records_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let mut writer = open_writer(&path, 3);
        let mut bad = record(20, 10);
        assert!(writer.append(&bad).is_err());
        bad = record(1, 2);
        bad.kernel_result = 7;
        assert!(writer.append(&bad).is_err());
        writer.append(&record(1, 2)).unwrap();
        writer
            .file
            .write_all_at(&[0; 8], writer.header.slot_offset(1) + COMMIT_OFFSET as u64)
            .unwrap();
        let error = Reader::open(&path)
            .unwrap()
            .read_window(0, 10, None, None, 1)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
    }
}
