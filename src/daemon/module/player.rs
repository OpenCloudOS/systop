// Data player for daemon mode
//
// Reads recorded data files and supports playback with
// time navigation, speed control, and pause/resume.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};

use super::block::{BLOCK_HEADER_SIZE, BlockHeader, decompress_block};
use super::recorder::{FileHeader, ModuleId, RecordHeader};

/// A single record read from file
#[derive(Debug, Clone)]
pub struct PlaybackRecord {
    /// Timestamp (unix millis)
    pub timestamp: u64,
    /// Module that produced this record
    pub module_id: ModuleId,
    /// Serialized data payload
    pub data: Vec<u8>,
}

/// Playback speed multiplier
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlaybackSpeed {
    Half,   // 0.5x
    Normal, // 1x
    Double, // 2x
    Quad,   // 4x
}

impl PlaybackSpeed {
    pub fn multiplier(&self) -> f64 {
        match self {
            Self::Half => 0.5,
            Self::Normal => 1.0,
            Self::Double => 2.0,
            Self::Quad => 4.0,
        }
    }

    pub fn next(&self) -> Self {
        match self {
            Self::Half => Self::Normal,
            Self::Normal => Self::Double,
            Self::Double => Self::Quad,
            Self::Quad => Self::Quad,
        }
    }

    pub fn prev(&self) -> Self {
        match self {
            Self::Half => Self::Half,
            Self::Normal => Self::Half,
            Self::Double => Self::Normal,
            Self::Quad => Self::Double,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Half => "0.5x",
            Self::Normal => "1x",
            Self::Double => "2x",
            Self::Quad => "4x",
        }
    }
}

/// How to find a record's bytes.
#[derive(Debug, Clone, Copy)]
enum RecordLocation {
    /// Byte offset of the RecordHeader in the file (version 1).
    File(u64),
    /// Index into `DataPlayer::blocks` plus byte offset inside that block's
    /// decompressed payload (version 2).
    Block { block: usize, offset: usize },
}

/// Index entry for fast time-based seeking
#[derive(Debug, Clone)]
struct IndexEntry {
    /// Timestamp (unix millis)
    timestamp: u64,
    /// Where the record's bytes live
    location: RecordLocation,
    /// Module that produced the record (kept here so tick scans never need
    /// to touch the file, compressed or not)
    module_id: u8,
}

/// A compressed block's position in the file (version 2 only).
struct BlockInfo {
    /// File offset of the block header.
    file_offset: u64,
    /// Parsed header.
    header: BlockHeader,
}

/// Data player that reads and replays recorded data
pub struct DataPlayer {
    /// File reader
    reader: std::io::BufReader<fs::File>,
    /// File header
    pub header: FileHeader,
    /// Index for time-based seeking
    index: Vec<IndexEntry>,
    /// Current position in the index
    current_index: usize,
    /// Playback speed
    pub speed: PlaybackSpeed,
    /// Total number of records
    pub total_records: usize,
    /// Time range
    pub start_time: u64,
    pub end_time: u64,
    /// Block directory (version 2 only; empty for version 1).
    blocks: Vec<BlockInfo>,
    /// Decompressed payload of the block currently being read from,
    /// as `(block index, bytes)`. One block is held at a time.
    cached_block: Option<(usize, Vec<u8>)>,
}

impl DataPlayer {
    /// Open a data file and build the index
    pub fn open(path: &Path) -> Result<Self> {
        let file = fs::File::open(path)
            .with_context(|| format!("failed to open data file: {:?}", path))?;
        let file_size = file.metadata()?.len();
        let mut reader = std::io::BufReader::new(file);

        // Read file header
        let header_size = std::mem::size_of::<FileHeader>();
        let mut header_buf = vec![0u8; header_size];
        reader
            .read_exact(&mut header_buf)
            .context("failed to read file header")?;
        let header = FileHeader::from_bytes(&header_buf)
            .ok_or_else(|| anyhow::anyhow!("invalid file header (bad magic)"))?;

        let ver = { header.version };
        let intv = { header.tick };
        let mask = { header.module_mask };
        log::info!(
            "Opened data file: version={}, interval={}ms, modules=0x{:08x}",
            ver,
            intv,
            mask
        );

        // Build the index. Version 2 walks the block directory and
        // decompresses each block in turn — the payloads are pure record
        // streams, so the same header parsing applies; version 1 keeps the
        // legacy back-to-back scan.
        let data_start = header_size as u64;
        let mut index = Vec::new();
        let mut blocks = Vec::new();

        match ver {
            2 => build_block_index(&mut reader, file_size, data_start, &mut index, &mut blocks)?,
            _ => build_plain_index(&mut reader, file_size, data_start, &mut index)?,
        }

        let total_records = index.len();
        let start_time = index.first().map(|e| e.timestamp).unwrap_or(0);
        let end_time = index.last().map(|e| e.timestamp).unwrap_or(0);

        log::info!(
            "Built index: {} records, time range {}..{}",
            total_records,
            start_time,
            end_time
        );

        Ok(Self {
            reader,
            header,
            index,
            current_index: 0,
            speed: PlaybackSpeed::Normal,
            total_records,
            start_time,
            end_time,
            blocks,
            cached_block: None,
        })
    }

    /// Read the next record
    pub fn next_record(&mut self) -> Result<Option<PlaybackRecord>> {
        if self.current_index >= self.index.len() {
            return Ok(None);
        }

        let location = self.index[self.current_index].location;
        let (rec_header, data) = self.read_record_bytes(location)?;

        let module_id = ModuleId::from_u8(rec_header.module_id)
            .ok_or_else(|| anyhow::anyhow!("unknown module id: {}", rec_header.module_id))?;

        self.current_index += 1;

        Ok(Some(PlaybackRecord {
            timestamp: rec_header.timestamp,
            module_id,
            data,
        }))
    }

    /// Fetch one record's header and payload.
    ///
    /// Version 1 seeks straight to the file offset. Version 2 keeps a single
    /// decompressed block cached: sequential playback decompresses each
    /// block exactly once, and seeking only pays for the block it lands in.
    fn read_record_bytes(&mut self, location: RecordLocation) -> Result<(RecordHeader, Vec<u8>)> {
        let record_header_size = std::mem::size_of::<RecordHeader>();

        match location {
            RecordLocation::File(offset) => {
                self.reader.seek(SeekFrom::Start(offset))?;
                let mut header_buf = vec![0u8; record_header_size];
                self.reader.read_exact(&mut header_buf)?;
                let rec_header = RecordHeader::from_bytes(&header_buf)
                    .ok_or_else(|| anyhow::anyhow!("invalid record header at offset {}", offset))?;
                let mut data = vec![0u8; rec_header.data_len as usize];
                self.reader.read_exact(&mut data)?;
                Ok((rec_header, data))
            }
            RecordLocation::Block { block, offset } => {
                self.ensure_block_cached(block)?;
                // Borrow the cached payload without cloning it.
                let plain = self
                    .cached_block
                    .as_ref()
                    .map(|(_, bytes)| bytes.as_slice())
                    .expect("block was just cached");
                let rec_header = RecordHeader::from_bytes(&plain[offset..])
                    .ok_or_else(|| anyhow::anyhow!("invalid record header in block {}", block))?;
                let start = offset + record_header_size;
                let end = start + rec_header.data_len as usize;
                if end > plain.len() {
                    anyhow::bail!("record truncated inside block {}", block);
                }
                Ok((rec_header, plain[start..end].to_vec()))
            }
        }
    }

    /// Decompress block `block_idx` unless it is already cached.
    fn ensure_block_cached(&mut self, block_idx: usize) -> Result<()> {
        if let Some((cached, _)) = &self.cached_block
            && *cached == block_idx
        {
            return Ok(());
        }

        let info = self
            .blocks
            .get(block_idx)
            .ok_or_else(|| anyhow::anyhow!("block index {} out of range", block_idx))?;
        let compressed_len = info.header.compressed_len as usize;

        let mut buf = vec![0u8; BLOCK_HEADER_SIZE + compressed_len];
        self.reader.seek(SeekFrom::Start(info.file_offset))?;
        self.reader.read_exact(&mut buf)?;
        let plain = decompress_block(&info.header, &buf[BLOCK_HEADER_SIZE..])?;

        self.cached_block = Some((block_idx, plain));
        Ok(())
    }

    /// Read all records for a given timestamp (same tick)
    pub fn next_tick_records(&mut self) -> Result<Option<Vec<PlaybackRecord>>> {
        let first = match self.next_record()? {
            Some(r) => r,
            None => return Ok(None),
        };

        let tick_ts = first.timestamp;
        let mut records = vec![first];

        // Read all records with the same timestamp
        while self.current_index < self.index.len() {
            let next_ts = self.index[self.current_index].timestamp;
            // Records within 10ms of each other are considered same tick
            if next_ts.saturating_sub(tick_ts) > 10 {
                break;
            }
            if let Some(record) = self.next_record()? {
                records.push(record);
            }
        }

        Ok(Some(records))
    }

    /// Read records advancing until the next tick that contains data for the specified module.
    ///
    /// Skips ticks that don't contain any record for `target_module`, so the user
    /// can jump directly to the next meaningful data point for low-frequency modules.
    /// All intermediate records (from skipped ticks) are still returned so callers
    /// can apply them to keep other modules up-to-date.
    pub fn next_tick_for_module(
        &mut self,
        target_module: ModuleId,
    ) -> Result<Option<Vec<PlaybackRecord>>> {
        let mut all_records: Vec<PlaybackRecord> = Vec::new();
        loop {
            match self.next_tick_records()? {
                Some(records) => {
                    let has_target = records.iter().any(|r| r.module_id == target_module);
                    all_records.extend(records);
                    if has_target {
                        return Ok(Some(all_records));
                    }
                    // Otherwise keep scanning forward
                }
                None => {
                    // Reached end of file
                    if all_records.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(all_records));
                }
            }
        }
    }

    /// Skip backward until reaching a tick that contains data for the specified module.
    ///
    /// Moves `current_index` backward past ticks that don't contain `target_module`,
    /// landing at the start of the most recent prior tick that does.
    ///
    /// Robust to being called either mid-tick or right after a tick has been fully
    /// consumed (i.e. `current_index` already points to the next tick's first entry).
    pub fn skip_backward_for_module(&mut self, target_module: ModuleId) {
        if self.index.is_empty() {
            return;
        }

        // Anchor to the tick currently on screen. After a tick has been fully
        // consumed, `current_index` already points at the first entry of the
        // *next* tick, so anchoring on `current_index` itself would land us
        // back on the tick we are already displaying.
        let mut tick_start = self.displayed_tick_start();

        // Walk strictly backward from there, one tick at a time, until we find
        // one that has the target module.
        while tick_start > 0 {
            let prev_end = tick_start - 1;
            let prev_start = self.tick_start_of(prev_end);

            if self.tick_has_module(prev_start, target_module) {
                self.current_index = prev_start;
                return;
            }
            tick_start = prev_start;
        }

        // No earlier tick has the target module: rewind to the very beginning.
        self.current_index = 0;
    }

    /// Index of the first entry of the tick currently being displayed.
    ///
    /// After a tick has been fully consumed, `current_index` points at the
    /// first entry of the next tick (or `index.len()` if past the end), so the
    /// displayed tick is the one immediately before it; otherwise it is the
    /// tick containing `current_index`.
    fn displayed_tick_start(&self) -> usize {
        if self.current_index == 0 {
            return 0;
        }
        if self.current_index >= self.index.len() {
            return self.tick_start_of(self.index.len() - 1);
        }
        let cur_ts = self.index[self.current_index].timestamp;
        let prev_ts = self.index[self.current_index - 1].timestamp;
        if cur_ts.saturating_sub(prev_ts) > 10 {
            self.tick_start_of(self.current_index - 1)
        } else {
            self.tick_start_of(self.current_index)
        }
    }

    /// Find the index of the first entry sharing a tick with `idx`.
    fn tick_start_of(&self, idx: usize) -> usize {
        let ts = self.index[idx].timestamp;
        let mut start = idx;
        while start > 0 {
            let prev_ts = self.index[start - 1].timestamp;
            if ts.saturating_sub(prev_ts) > 10 {
                break;
            }
            start -= 1;
        }
        start
    }

    /// Check whether the tick beginning at `tick_start` contains a record for `target_module`.
    ///
    /// Answers purely from the index — no file access, so it works the same
    /// whether records sit in a compressed block or in a plain stream.
    fn tick_has_module(&self, tick_start: usize, target_module: ModuleId) -> bool {
        let tick_ts = self.index[tick_start].timestamp;
        for entry in &self.index[tick_start..] {
            if entry.timestamp.saturating_sub(tick_ts) > 10 {
                break;
            }
            if let Some(mid) = ModuleId::from_u8(entry.module_id)
                && mid == target_module
            {
                return true;
            }
        }
        false
    }

    /// Seek to a specific timestamp using binary search
    pub fn seek_to_time(&mut self, timestamp: u64) -> Result<()> {
        let idx = self.index.partition_point(|e| e.timestamp < timestamp);
        self.current_index = idx.min(self.index.len().saturating_sub(1));
        Ok(())
    }

    /// Jump backward by a number of ticks
    pub fn skip_backward(&mut self, ticks: usize) {
        let mut skipped = 0;
        let mut last_ts = self.current_timestamp();
        while self.current_index > 0 && skipped < ticks {
            self.current_index -= 1;
            let ts = self.index[self.current_index].timestamp;
            if last_ts.saturating_sub(ts) > 10 {
                skipped += 1;
                last_ts = ts;
            }
        }
    }

    /// Get current timestamp
    pub fn current_timestamp(&self) -> u64 {
        if self.current_index < self.index.len() {
            self.index[self.current_index].timestamp
        } else {
            self.end_time
        }
    }

    /// Timestamp of the tick currently rendered on screen.
    ///
    /// `current_index` points at the *next* tick once `next_tick_records()`
    /// has consumed a tick, so `current_timestamp()` would report the
    /// upcoming tick's time — one tick (e.g. 1s) ahead of the data actually
    /// being displayed. This returns the timestamp of the on-screen tick.
    pub fn displayed_timestamp(&self) -> u64 {
        if self.index.is_empty() {
            return self.end_time;
        }
        self.index[self.displayed_tick_start()].timestamp
    }

    /// Get progress as a fraction (0.0 to 1.0)
    pub fn progress(&self) -> f64 {
        if self.index.is_empty() {
            return 0.0;
        }
        self.current_index as f64 / self.index.len() as f64
    }

    /// Increase playback speed
    pub fn speed_up(&mut self) {
        self.speed = self.speed.next();
    }

    /// Decrease playback speed
    pub fn slow_down(&mut self) {
        self.speed = self.speed.prev();
    }

    /// Check if playback is finished
    pub fn is_finished(&self) -> bool {
        self.current_index >= self.index.len()
    }

    /// Get the total number of distinct ticks in the file
    pub fn total_ticks(&self) -> usize {
        if self.index.is_empty() {
            return 0;
        }
        let mut count = 1usize;
        let mut last_ts = self.index[0].timestamp;
        for entry in &self.index[1..] {
            if entry.timestamp.saturating_sub(last_ts) > 10 {
                count += 1;
                last_ts = entry.timestamp;
            }
        }
        count
    }

    /// Get the current tick number (1-based)
    pub fn current_tick(&self) -> usize {
        if self.index.is_empty() || self.current_index == 0 {
            return if self.index.is_empty() { 0 } else { 1 };
        }
        let target_idx = if self.current_index >= self.index.len() {
            self.index.len() - 1
        } else {
            self.current_index
        };
        let target_ts = self.index[target_idx].timestamp;
        let mut tick = 1usize;
        let mut last_ts = self.index[0].timestamp;
        for entry in &self.index[1..] {
            if entry.timestamp >= target_ts {
                break;
            }
            if entry.timestamp.saturating_sub(last_ts) > 10 {
                tick += 1;
                last_ts = entry.timestamp;
            }
        }
        tick
    }

    /// Reset to the beginning of the file
    pub fn seek_to_start(&mut self) {
        self.current_index = 0;
    }

    /// Get the configured collection interval (ms) from the file header.
    pub fn tick(&self) -> u64 {
        self.header.tick as u64
    }
}

/// Version 1: records written back to back after the file header.
fn build_plain_index(
    reader: &mut std::io::BufReader<fs::File>,
    file_size: u64,
    data_start: u64,
    index: &mut Vec<IndexEntry>,
) -> Result<()> {
    let record_header_size = std::mem::size_of::<RecordHeader>();
    let mut offset = data_start;

    while offset + record_header_size as u64 <= file_size {
        let mut rec_buf = vec![0u8; record_header_size];
        reader.seek(SeekFrom::Start(offset))?;
        if reader.read_exact(&mut rec_buf).is_err() {
            break;
        }

        if let Some(rec_header) = RecordHeader::from_bytes(&rec_buf) {
            index.push(IndexEntry {
                timestamp: rec_header.timestamp,
                location: RecordLocation::File(offset),
                module_id: rec_header.module_id,
            });
            offset += record_header_size as u64 + rec_header.data_len as u64;
        } else {
            break;
        }
    }
    Ok(())
}

/// Version 2: walk the block chain, decompress each block and index the
/// records inside. Decompressing is cheap relative to what the plain scan
/// costs (lz4 runs at multiple GB/s) and buys exact timestamps plus the
/// module id in the index, which keeps every later tick scan off the disk.
fn build_block_index(
    reader: &mut std::io::BufReader<fs::File>,
    file_size: u64,
    data_start: u64,
    index: &mut Vec<IndexEntry>,
    blocks: &mut Vec<BlockInfo>,
) -> Result<()> {
    let record_header_size = std::mem::size_of::<RecordHeader>();
    let mut offset = data_start;

    while offset + BLOCK_HEADER_SIZE as u64 <= file_size {
        reader.seek(SeekFrom::Start(offset))?;
        let mut bh_buf = [0u8; BLOCK_HEADER_SIZE];
        if reader.read_exact(&mut bh_buf).is_err() {
            break;
        }
        let Some(header) = BlockHeader::from_bytes(&bh_buf) else {
            break;
        };

        let compressed_len = header.compressed_len as u64;
        let mut payload = vec![0u8; compressed_len as usize];
        if reader.read_exact(&mut payload).is_err() {
            break; // truncated tail: keep what parsed so far
        }

        let plain = match decompress_block(&header, &payload) {
            Ok(p) => p,
            Err(e) => {
                // A corrupt or truncated block ends the usable data.
                log::warn!("stopping index build at offset {}: {}", offset, e);
                break;
            }
        };

        let block_idx = blocks.len();
        let record_count = header.record_count;
        let mut pos = 0usize;
        for _ in 0..record_count {
            if pos + record_header_size > plain.len() {
                break;
            }
            let Some(rec_header) = RecordHeader::from_bytes(&plain[pos..]) else {
                break;
            };
            index.push(IndexEntry {
                timestamp: rec_header.timestamp,
                location: RecordLocation::Block {
                    block: block_idx,
                    offset: pos,
                },
                module_id: rec_header.module_id,
            });
            pos += record_header_size + rec_header.data_len as usize;
        }

        blocks.push(BlockInfo {
            file_offset: offset,
            header,
        });
        offset += BLOCK_HEADER_SIZE as u64 + compressed_len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::pipeline::RecordPipeline;
    use super::super::storage::{RotatingStorage, StorageConfig};

    use super::*;

    fn temp_storage() -> (tempfile::TempDir, RotatingStorage) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = StorageConfig {
            output_dir: dir.path().to_path_buf(),
            prefix: "t".into(),
            extension: "dat".into(),
            rotate_interval_sec: 0,
            max_age_sec: 0,
            max_total_bytes: 0,
        };
        let storage = RotatingStorage::new(cfg).expect("storage");
        (dir, storage)
    }

    /// Record through the real pipeline (compressed blocks, version 2) and
    /// read back through DataPlayer: exercises the block format, the block
    /// index build and the lazy decompression path end to end.
    #[test]
    fn player_reads_back_compressed_recording() {
        const N: u8 = 30;
        let (dir, storage) = temp_storage();

        {
            let mut pipeline = RecordPipeline::spawn(storage, 1024, 1000, 0x1, 64).expect("spawn");
            for i in 0..N {
                pipeline.submit(3, vec![i; 100]).expect("submit");
                // Spread over distinct ticks (the 10ms same-tick window).
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            pipeline.shutdown_and_join().expect("shutdown");
        }

        let file = crate::daemon::module::single_file_in(dir.path());
        let mut player = DataPlayer::open(&file).expect("open");

        assert_eq!({ player.header.version }, 2, "pipeline writes version 2");
        assert_eq!(player.total_records, N as usize);

        // Sequential playback must return every record intact.
        let mut seen: Vec<(u8, Vec<u8>)> = Vec::new();
        while let Some(record) = player.next_record().expect("next_record") {
            seen.push((record.module_id as u8, record.data));
        }
        assert_eq!(seen.len(), N as usize);
        for (i, (module_id, data)) in seen.iter().enumerate() {
            assert_eq!(*module_id, 3);
            assert_eq!(data, &vec![i as u8; 100]);
        }

        // Seeking backwards must land on the right record and replay it.
        let mid_ts = player.start_time + (player.end_time - player.start_time) / 2;
        player.seek_to_time(mid_ts).expect("seek");
        let record = player
            .next_record()
            .expect("next after seek")
            .expect("record after seek");
        assert!(
            record.timestamp >= mid_ts,
            "seek must land at or after the target time"
        );
        assert_eq!(record.data.len(), 100);
    }

    /// The legacy layout (version 1, records back to back) must keep
    /// working unchanged.
    #[test]
    fn player_still_reads_legacy_layout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("legacy.dat");

        let mut buf = Vec::new();
        buf.extend_from_slice(FileHeader::legacy(1000, 0x1).to_bytes());
        for (ts, payload) in [(100u64, vec![1u8; 8]), (200u64, vec![2u8; 8])] {
            let rh = RecordHeader {
                timestamp: ts,
                module_id: 3,
                data_len: payload.len() as u32,
            };
            buf.extend_from_slice(rh.to_bytes());
            buf.extend_from_slice(&payload);
        }
        fs::write(&path, &buf).expect("write");

        let mut player = DataPlayer::open(&path).expect("open");
        assert_eq!({ player.header.version }, 1);
        assert_eq!(player.total_records, 2);

        let first = player.next_record().expect("next").expect("record");
        assert_eq!(first.timestamp, 100);
        assert_eq!(first.data, vec![1u8; 8]);

        let second = player.next_record().expect("next").expect("record");
        assert_eq!(second.timestamp, 200);
        assert_eq!(second.data, vec![2u8; 8]);

        assert!(player.next_record().expect("next").is_none());
    }

    /// A truncated block (crash mid-write) must yield the records that made
    /// it to disk instead of failing the whole open.
    #[test]
    fn truncated_tail_still_yields_complete_records() {
        let (dir, storage) = temp_storage();

        {
            // 40 records * 77 bytes = ~3 KiB, so a 1 KiB threshold spans
            // several blocks: earlier ones stay intact when the tail breaks.
            let mut pipeline = RecordPipeline::spawn(storage, 1024, 1000, 0x1, 64).expect("spawn");
            for i in 0..40u8 {
                pipeline.submit(3, vec![i; 64]).expect("submit");
            }
            pipeline.shutdown_and_join().expect("shutdown");
        }

        let file = crate::daemon::module::single_file_in(dir.path());
        let original = fs::read(&file).expect("read");
        // Chop off half of the last block's payload.
        let mut cut = original.clone();
        cut.truncate(original.len() - 100);
        fs::write(&file, &cut).expect("rewrite");

        let mut player = DataPlayer::open(&file).expect("open");
        let mut count = 0usize;
        while let Some(record) = player.next_record().expect("next") {
            assert_eq!(record.data.len(), 64);
            count += 1;
        }
        // The damaged tail block is dropped, but earlier blocks survive.
        assert!(count > 0, "records before the truncated block must survive");
        assert!(count < 40, "the truncated block should not fully parse");
    }
}
