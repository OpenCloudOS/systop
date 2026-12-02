// Data recorder for daemon mode
//
// Serializes monitoring module data into a compact binary format
// and writes to rotating storage files.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::pipeline::{PipelineSnapshot, RecordPipeline};
use super::storage::{RotatingStorage, StorageConfig};

/// File header magic bytes
const FILE_MAGIC: &[u8; 4] = b"STRC";
/// Current file format version
///
/// 1 = records written back to back
/// 2 = records grouped into lz4-compressed blocks (see `block.rs`)
const FILE_VERSION: u16 = 2;

/// Module identifier for serialization
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ModuleId {
    Cpu = 0,
    Vmm = 1,
    Process = 2,
    Irq = 3,
    Msr = 4,
    Net = 5,
    Io = 6,
    Memory = 7,
    Home = 8,
    Numa = 9,
}

impl ModuleId {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Cpu),
            1 => Some(Self::Vmm),
            2 => Some(Self::Process),
            3 => Some(Self::Irq),
            4 => Some(Self::Msr),
            5 => Some(Self::Net),
            6 => Some(Self::Io),
            7 => Some(Self::Memory),
            8 => Some(Self::Home),
            9 => Some(Self::Numa),
            _ => None,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_lowercase().as_str() {
            "cpu" => Some(Self::Cpu),
            "memory" | "mem" => Some(Self::Memory),
            "irq" => Some(Self::Irq),
            "net" | "network" => Some(Self::Net),
            "io" => Some(Self::Io),
            "vmm" => Some(Self::Vmm),
            "msr" => Some(Self::Msr),
            "home" | "homepage" => Some(Self::Home),
            "numa" => Some(Self::Numa),
            "process" | "proc" => Some(Self::Process),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "mem",
            Self::Irq => "irq",
            Self::Net => "net",
            Self::Io => "io",
            Self::Vmm => "vmm",
            Self::Msr => "msr",
            Self::Home => "home",
            Self::Numa => "numa",
            Self::Process => "process",
        }
    }
}

/// File header (32 bytes, fixed size)
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct FileHeader {
    /// Magic bytes: b"STRC"
    pub magic: [u8; 4],
    /// Format version
    pub version: u16,
    /// Flags (reserved)
    pub flags: u16,
    /// Start timestamp (unix millis)
    pub start_timestamp: u64,
    /// Collection interval in milliseconds
    pub tick: u32,
    /// Bit mask of enabled modules
    pub module_mask: u32,
    /// Reserved for future use
    pub reserved: [u8; 8],
}

impl FileHeader {
    /// Header for the current format ([`FILE_VERSION`]).
    pub fn new(tick: u32, module_mask: u32) -> Self {
        Self::with_version(FILE_VERSION, tick, module_mask)
    }

    /// Header for the uncompressed legacy layout, produced when
    /// `[module] compress = false` keeps recordings on version 1.
    pub fn legacy(tick: u32, module_mask: u32) -> Self {
        Self::with_version(1, tick, module_mask)
    }

    fn with_version(version: u16, tick: u32, module_mask: u32) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        Self {
            magic: *FILE_MAGIC,
            version,
            flags: 0,
            start_timestamp: now,
            tick,
            module_mask,
            reserved: [0u8; 8],
        }
    }

    pub fn to_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self as *const Self as *const u8,
                std::mem::size_of::<Self>(),
            )
        }
    }

    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < std::mem::size_of::<Self>() {
            return None;
        }
        let header: Self = unsafe { std::ptr::read_unaligned(data.as_ptr() as *const Self) };
        if &header.magic != FILE_MAGIC {
            return None;
        }
        Some(header)
    }
}

/// Record header for each data record
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct RecordHeader {
    /// Timestamp (unix millis)
    pub timestamp: u64,
    /// Module that produced this record
    pub module_id: u8,
    /// Length of the data payload
    pub data_len: u32,
}

impl RecordHeader {
    pub fn to_bytes(&self) -> &[u8] {
        unsafe {
            std::slice::from_raw_parts(
                self as *const Self as *const u8,
                std::mem::size_of::<Self>(),
            )
        }
    }

    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < std::mem::size_of::<Self>() {
            return None;
        }
        let header: Self = unsafe { std::ptr::read_unaligned(data.as_ptr() as *const Self) };
        Some(header)
    }
}

/// Knobs for the background compression pipeline.
#[derive(Debug, Clone, Copy)]
pub struct RecorderOptions {
    /// Group records into lz4-compressed blocks (file format version 2) and
    /// hand them to a worker thread. `false` keeps the legacy layout:
    /// records written straight through on the calling thread (version 1).
    pub compress: bool,
    /// Uncompressed bytes accumulated before a block is emitted.
    pub block_threshold_bytes: usize,
    /// How many snapshots may sit in the queue before the oldest is dropped.
    pub queue_capacity: usize,
}

impl Default for RecorderOptions {
    fn default() -> Self {
        Self {
            compress: true,
            block_threshold_bytes: 1024 * 1024,
            queue_capacity: 256,
        }
    }
}

/// Where records actually go.
enum Sink {
    /// Legacy layout: records written back to back on the calling thread.
    Plain(RotatingStorage),
    /// Compressed blocks built on a worker thread.
    Blocked(RecordPipeline),
}

/// Data recorder.
///
/// With `compress = true` (the default) recording is fire-and-forget:
/// `record()` only moves bytes into a bounded queue, so the collection loop
/// never waits on lz4 or on the disk — compression, block framing, rotation
/// and fsync all happen on the worker thread (see `pipeline.rs`).
///
/// With `compress = false` the legacy behaviour is kept: records are written
/// straight through and rotation is driven from the collection loop.
pub struct DataRecorder {
    sink: Sink,
    /// File header parameters, needed when rotating in plain mode.
    tick: u32,
    module_mask: u32,
    /// Records accepted. A queue overflow may drop some before they land,
    /// so this is an upper bound on what reaches disk.
    pub total_records: u64,
}

impl DataRecorder {
    /// Open storage and start recording.
    ///
    /// `RotatingStorage::new` creates the first file; the file header is
    /// written either by the worker thread (compressed) or right here
    /// (legacy).
    pub fn new(
        storage_config: StorageConfig,
        tick: u32,
        module_mask: u32,
        options: RecorderOptions,
    ) -> Result<Self> {
        let sink = if options.compress {
            let storage = RotatingStorage::new(storage_config)?;
            Sink::Blocked(RecordPipeline::spawn(
                storage,
                options.block_threshold_bytes,
                tick,
                module_mask,
                options.queue_capacity,
            )?)
        } else {
            let mut storage = RotatingStorage::new(storage_config)?;
            let header = FileHeader::legacy(tick, module_mask);
            storage
                .write(header.to_bytes())
                .context("failed to write file header")?;
            Sink::Plain(storage)
        };

        Ok(Self {
            sink,
            tick,
            module_mask,
            total_records: 0,
        })
    }

    /// Hand a serialised snapshot to the recorder.
    ///
    /// Takes ownership of `data` so it can be moved instead of copied. In
    /// compressed mode this never blocks: when the queue is full the oldest
    /// snapshot is dropped and counted.
    pub fn record(&mut self, module_id: ModuleId, data: Vec<u8>) -> Result<()> {
        match &mut self.sink {
            Sink::Plain(storage) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let header = RecordHeader {
                    timestamp: now,
                    module_id: module_id as u8,
                    data_len: data.len() as u32,
                };
                storage
                    .write(header.to_bytes())
                    .context("failed to write record header")?;
                storage
                    .write(&data)
                    .context("failed to write record data")?;
            }
            Sink::Blocked(pipeline) => {
                pipeline.submit(module_id as u8, data)?;
            }
        }

        self.total_records += 1;
        Ok(())
    }

    /// Rotation check, driven from the collection loop.
    ///
    /// Only the legacy layout rotates here. Compressed recordings rotate on
    /// the worker thread, where the pending block is flushed first so a
    /// block never straddles two files — for those this is a no-op.
    pub fn maybe_rotate_by_time(&mut self) -> Result<()> {
        if let Sink::Plain(ref mut storage) = self.sink
            && storage.maybe_rotate_by_time()?
        {
            let header = FileHeader::legacy(self.tick, self.module_mask);
            storage
                .write(header.to_bytes())
                .context("failed to write file header")?;
        }
        Ok(())
    }

    /// Stop recording: flush the tail block (compressed), fsync and join the
    /// worker thread.
    pub fn shutdown(&mut self) -> Result<()> {
        match &mut self.sink {
            Sink::Plain(storage) => storage.sync_all(),
            Sink::Blocked(pipeline) => pipeline.shutdown_and_join(),
        }
    }

    /// Point-in-time counters for `daemon status`.
    pub fn stats(&self) -> PipelineSnapshot {
        match &self.sink {
            Sink::Plain(_) => PipelineSnapshot {
                records: self.total_records,
                blocks: 0,
                raw_bytes: 0,
                stored_bytes: 0,
                dropped: 0,
            },
            Sink::Blocked(pipeline) => pipeline.snapshot_stats(),
        }
    }
}
