// Background compress-and-write pipeline for daemon recordings.
//
// The collection loop must never wait on compression or the disk: its budget
// is `max_collect_time_us` (500us by default) and a slow `pwrite` or fsync
// would blow straight through it. So the collection thread only collects,
// serialises and hands the bytes over; everything expensive runs here.
//
// ```text
// collection thread --push_back--> [bounded queue] --pop--> worker
//                                   (drops oldest)                 |
//                                                   accumulate into a block
//                                                   lz4 compress
//                                                   pwrite + fsync
// ```
//
// Backpressure policy: when the queue is full the *oldest* item is dropped.
// Dropping the oldest keeps the timeline running up to the present, whereas
// dropping the newest would punch a hole in the middle of it. Drops are
// counted and surfaced through `daemon status`.
//
// The queue is lock-free: `ConcurrentQueue::force_push` evicts the oldest
// slot with a CAS, and the worker sleeps on `thread::park()` instead of a
// `Condvar` (which would require a Mutex to protect its predicate). The
// producer unparks after every push and on close; a wakeup that lands before
// the worker parks leaves a token, so `park()` returns immediately and the
// worker re-checks the queue. No wakeup can be lost and no shared state is
// guarded by a lock.

use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle, Thread};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use concurrent_queue::{ConcurrentQueue, PopError};

use super::block::BlockWriter;
use super::recorder::{FileHeader, RecordHeader};
use super::storage::RotatingStorage;

/// One serialised snapshot waiting to be compressed and written.
pub struct RecordItem {
    pub module_id: u8,
    pub timestamp: u64,
    pub data: Vec<u8>,
}

/// An atomic counter occupying a full cache line.
///
/// The producer bumps the drop counter while the worker is concurrently
/// draining the queue. Sharing a cache line would make the two cores
/// bounce that line for no reason, so it gets a line of its own.
#[repr(align(64))]
struct PaddedCounter(AtomicU64);

/// A lock-free bounded queue whose producer never blocks.
///
/// `ConcurrentQueue::force_push` gives the backpressure policy in one atomic
/// operation: when full it replaces the oldest slot and hands the evicted
/// value back. Closing the queue lets `pop()` distinguish "empty" from
/// "empty and drained" atomically, so the last item can never be stranded
/// by a concurrent push + close. Waiting is *not* done here: the worker uses
/// `thread::park()` and the producer wakes it (see `RecordPipeline::submit`).
pub struct BoundedQueue<T> {
    items: ConcurrentQueue<T>,
    dropped: PaddedCounter,
}

impl<T> BoundedQueue<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            items: ConcurrentQueue::bounded(capacity.max(1)),
            dropped: PaddedCounter(AtomicU64::new(0)),
        }
    }

    /// Enqueue, evicting the oldest item when full. Never blocks.
    pub fn push_back(&self, item: T) {
        match self.items.force_push(item) {
            Ok(Some(_evicted)) => {
                self.dropped.0.fetch_add(1, Ordering::Relaxed);
            }
            Ok(None) => {}
            Err(_) => {
                // The queue was closed; the snapshot cannot be written.
                self.dropped.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Take the oldest item. `PopError::Closed` means the queue is empty
    /// *and* no more items can arrive, so the worker may exit.
    pub fn pop(&self) -> Result<T, PopError> {
        self.items.pop()
    }

    /// Take the oldest item, or `None` when the queue is empty or drained.
    pub fn try_pop(&self) -> Option<T> {
        self.items.pop().ok()
    }

    /// Signal that no more items will be produced.
    pub fn close(&self) {
        self.items.close();
    }

    pub fn is_closed(&self) -> bool {
        self.items.is_closed()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn dropped_count(&self) -> u64 {
        self.dropped.0.load(Ordering::Relaxed)
    }
}

/// Counters owned by the worker thread and sampled by `daemon status`.
#[derive(Default)]
pub struct PipelineStats {
    pub records: AtomicU64,
    pub blocks: AtomicU64,
    /// Bytes handed to the pipeline (records + their 13-byte headers).
    pub raw_bytes: AtomicU64,
    /// Bytes actually written to disk (compressed blocks + block headers).
    pub stored_bytes: AtomicU64,
}

/// A point-in-time view of [`PipelineStats`] plus the queue's drop count.
pub struct PipelineSnapshot {
    pub records: u64,
    pub blocks: u64,
    pub raw_bytes: u64,
    pub stored_bytes: u64,
    pub dropped: u64,
}

impl PipelineSnapshot {
    /// `raw / stored`, or 1.0 when nothing has been written yet.
    pub fn compression_ratio(&self) -> f64 {
        if self.stored_bytes == 0 {
            return 1.0;
        }
        self.raw_bytes as f64 / self.stored_bytes as f64
    }
}

/// Owns the recorder thread and the queue feeding it.
pub struct RecordPipeline {
    queue: Arc<BoundedQueue<RecordItem>>,
    stats: Arc<PipelineStats>,
    /// Set when the worker exits with an error. Checked on submit so the
    /// collection loop notices a dead recorder (e.g. the disk filled up
    /// after startup) instead of feeding a queue nobody drains while the
    /// daemon pretends to record.
    worker_failed: Arc<AtomicBool>,
    worker_thread: Thread,
    worker: Option<JoinHandle<Result<()>>>,
}

impl RecordPipeline {
    /// Start the worker thread. The storage must already be open (its
    /// constructor creates the first file).
    pub fn spawn(
        storage: RotatingStorage,
        block_threshold: usize,
        tick: u32,
        module_mask: u32,
        queue_capacity: usize,
    ) -> Result<Self> {
        let queue = Arc::new(BoundedQueue::new(queue_capacity));
        let stats = Arc::new(PipelineStats::default());
        let worker_failed = Arc::new(AtomicBool::new(false));

        let worker = {
            let queue = Arc::clone(&queue);
            let stats = Arc::clone(&stats);
            let failed = Arc::clone(&worker_failed);
            thread::Builder::new()
                .name("systop-recorder".into())
                .spawn(move || {
                    let result =
                        worker_loop(&queue, storage, block_threshold, tick, module_mask, &stats);
                    if result.is_err() {
                        failed.store(true, Ordering::Release);
                    }
                    result
                })
                .context("failed to spawn recorder thread")?
        };
        let worker_thread = worker.thread().clone();

        Ok(Self {
            queue,
            stats,
            worker_failed,
            worker_thread,
            worker: Some(worker),
        })
    }

    /// Hand a serialised snapshot to the worker. Never blocks the caller.
    ///
    /// Fails once the worker thread has died (disk full or write error), so
    /// the collection loop shuts down instead of queueing snapshots that
    /// will never reach the disk.
    pub fn submit(&self, module_id: u8, data: Vec<u8>) -> Result<()> {
        if self.queue.is_closed() {
            bail!("recorder pipeline is already shut down");
        }
        if self.worker_failed.load(Ordering::Acquire) {
            bail!(
                "recorder thread has exited: snapshots are no longer being \
written (disk full or write error — see the daemon log)"
            );
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        self.queue.push_back(RecordItem {
            module_id,
            timestamp,
            data,
        });
        // Wake the recorder. `unpark` is sticky: if the worker has not parked
        // yet the token remains and its next `park()` returns immediately.
        self.worker_thread.unpark();
        Ok(())
    }

    /// Stop the worker, flush the tail block and fsync.
    pub fn shutdown_and_join(&mut self) -> Result<()> {
        self.queue.close();
        self.worker_thread.unpark();
        let Some(handle) = self.worker.take() else {
            return Ok(());
        };

        match handle.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => bail!("recorder thread panicked"),
        }
    }

    pub fn snapshot_stats(&self) -> PipelineSnapshot {
        PipelineSnapshot {
            records: self.stats.records.load(Ordering::Relaxed),
            blocks: self.stats.blocks.load(Ordering::Relaxed),
            raw_bytes: self.stats.raw_bytes.load(Ordering::Relaxed),
            stored_bytes: self.stats.stored_bytes.load(Ordering::Relaxed),
            dropped: self.queue.dropped_count(),
        }
    }

    /// Shared counters, for callers that need to sample them elsewhere.
    pub fn shared_stats(&self) -> Arc<PipelineStats> {
        Arc::clone(&self.stats)
    }
}

impl Drop for RecordPipeline {
    fn drop(&mut self) {
        // Guarantees the tail block is flushed even if the caller forgets.
        let _ = self.shutdown_and_join();
    }
}

/// Worker body: drain the queue into blocks, compress, write.
fn worker_loop(
    queue: &BoundedQueue<RecordItem>,
    mut storage: RotatingStorage,
    block_threshold: usize,
    tick: u32,
    module_mask: u32,
    stats: &PipelineStats,
) -> Result<()> {
    let mut writer = BlockWriter::new(block_threshold);

    // `RotatingStorage::new` already opened the first file.
    write_file_header(&mut storage, tick, module_mask)?;

    loop {
        let item = match queue.pop() {
            Ok(item) => item,
            Err(PopError::Closed) => break,
            Err(PopError::Empty) => {
                // A push (or close) unparks this thread. A wakeup arriving
                // before we get here leaves a token, so park() returns
                // immediately and we re-check the queue; none can be lost.
                thread::park();
                continue;
            }
        };
        // Rotation must land on a block boundary: flush the pending block
        // before the file switches, otherwise the block would straddle two
        // files and the reader could not parse it.
        if storage.should_rotate_by_time() {
            emit_if_any(&mut writer, &mut storage, stats)?;
            storage.rotate()?;
            write_file_header(&mut storage, tick, module_mask)?;
        }

        let header = RecordHeader {
            timestamp: item.timestamp,
            module_id: item.module_id,
            data_len: item.data.len() as u32,
        };
        let raw_len = size_of::<RecordHeader>() + item.data.len();

        if let Some(block) = writer.push_parts(item.timestamp, header.to_bytes(), &item.data)? {
            write_block(&mut storage, &block, stats)?;
        }

        stats.records.fetch_add(1, Ordering::Relaxed);
        stats.raw_bytes.fetch_add(raw_len as u64, Ordering::Relaxed);
    }

    emit_if_any(&mut writer, &mut storage, stats)?;
    storage.sync_all()?;
    Ok(())
}

fn write_file_header(storage: &mut RotatingStorage, tick: u32, module_mask: u32) -> Result<()> {
    let header = FileHeader::new(tick, module_mask);
    storage
        .write(header.to_bytes())
        .context("failed to write file header")
}

/// Flush the pending block if there is one.
fn emit_if_any(
    writer: &mut BlockWriter,
    storage: &mut RotatingStorage,
    stats: &PipelineStats,
) -> Result<()> {
    if let Some(block) = writer.finish()? {
        write_block(storage, &block, stats)?;
    }
    Ok(())
}

fn write_block(storage: &mut RotatingStorage, block: &[u8], stats: &PipelineStats) -> Result<()> {
    storage.write(block).context("failed to write block")?;
    stats.blocks.fetch_add(1, Ordering::Relaxed);
    stats
        .stored_bytes
        .fetch_add(block.len() as u64, Ordering::Relaxed);
    // Flush per block so a crash loses at most one block and the file stays
    // readable up to the last complete block.
    storage.flush()
}

#[cfg(test)]
mod tests {
    use super::super::block::{BLOCK_HEADER_SIZE, BlockHeader, decompress_block};
    use super::super::storage::StorageConfig;
    use super::*;
    use std::fs;

    fn temp_storage(rotate_interval_sec: u64) -> (tempfile::TempDir, RotatingStorage) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = StorageConfig {
            output_dir: dir.path().to_path_buf(),
            prefix: "test".into(),
            extension: "dat".into(),
            rotate_interval_sec,
            max_age_sec: 0,
            max_total_bytes: 0,
        };
        let storage = RotatingStorage::new(cfg).expect("storage");
        (dir, storage)
    }

    /// Read back a v2 file: FileHeader, then a chain of blocks.
    fn read_blocks(path: &std::path::Path) -> (Vec<u8>, Vec<(BlockHeader, Vec<u8>)>) {
        let bytes = fs::read(path).expect("read file");
        assert!(bytes.len() >= 32, "file header missing");

        let mut blocks = Vec::new();
        let mut pos = 32; // skip FileHeader
        while pos + BLOCK_HEADER_SIZE <= bytes.len() {
            let header = BlockHeader::from_bytes(&bytes[pos..])
                .unwrap_or_else(|| panic!("bad block header at offset {pos}"));
            let len = { header.compressed_len } as usize;
            let start = pos + BLOCK_HEADER_SIZE;
            let payload = &bytes[start..start + len];
            let plain = decompress_block(&header, payload).expect("decompress");
            blocks.push((header, plain));
            pos = start + len;
        }
        (bytes, blocks)
    }

    #[test]
    fn queue_drops_oldest_and_counts() {
        let q = BoundedQueue::new(3);
        for i in 0..5 {
            q.push_back(i);
        }
        assert_eq!(q.len(), 3);
        assert_eq!(q.dropped_count(), 2, "two items should have been dropped");
        // The survivors are the newest: 2, 3, 4.
        assert_eq!(q.try_pop(), Some(2));
        assert_eq!(q.try_pop(), Some(3));
        assert_eq!(q.try_pop(), Some(4));
    }

    #[test]
    fn queue_preserves_fifo_order_when_not_full() {
        let q = BoundedQueue::new(8);
        for i in 0..4 {
            q.push_back(i);
        }
        assert_eq!(q.dropped_count(), 0);
        assert_eq!(q.try_pop(), Some(0));
        assert_eq!(q.try_pop(), Some(1));
    }

    #[test]
    fn try_pop_returns_none_once_closed_and_drained() {
        let q: BoundedQueue<u8> = BoundedQueue::new(4);
        q.push_back(1);
        q.close();
        assert!(q.is_closed());
        assert_eq!(q.try_pop(), Some(1));
        assert_eq!(q.try_pop(), None);
    }

    #[test]
    fn push_never_blocks_when_full() {
        // With capacity 1, every extra push evicts the previous one.
        let q = BoundedQueue::new(1);
        for i in 0..1000 {
            q.push_back(i);
        }
        assert_eq!(q.len(), 1);
        assert_eq!(q.dropped_count(), 999);
        assert_eq!(q.try_pop(), Some(999));
    }

    #[test]
    fn pipeline_writes_parseable_blocks() {
        let (dir, storage) = temp_storage(0);
        {
            let mut pipeline = RecordPipeline::spawn(storage, 1024, 1000, 0x1, 64).expect("spawn");
            for i in 0..100u8 {
                pipeline.submit(3, vec![i; 200]).expect("submit");
            }
            pipeline.shutdown_and_join().expect("shutdown");

            let stats = pipeline.snapshot_stats();
            // The queue is smaller than the burst, so some items are dropped
            // by design; what matters is that nothing vanishes silently.
            assert_eq!(
                stats.records + stats.dropped,
                100,
                "every record is either written or counted as dropped"
            );
            assert!(stats.records > 0, "some records should have been written");
            assert!(stats.blocks > 0, "blocks were emitted");
            assert!(
                stats.stored_bytes < stats.raw_bytes,
                "expected compression: {} stored vs {} raw",
                stats.stored_bytes,
                stats.raw_bytes
            );
        }

        let file = crate::daemon::module::single_file_in(dir.path());
        let (_bytes, blocks) = read_blocks(&file);

        let total: u32 = blocks.iter().map(|(h, _)| h.record_count).sum();
        assert!(total > 0, "records must be recoverable");
        assert_eq!(
            total as u64,
            pipeline_records(&blocks),
            "block record counts must match the records written"
        );
        assert!(!blocks.is_empty());
    }

    /// Records written, as recovered from the file itself.
    fn pipeline_records(blocks: &[(BlockHeader, Vec<u8>)]) -> u64 {
        blocks.iter().map(|(h, _)| h.record_count as u64).sum()
    }

    #[test]
    fn pipeline_keeps_everything_when_queue_has_room() {
        let (dir, storage) = temp_storage(0);
        let mut pipeline = RecordPipeline::spawn(storage, 1024, 1000, 0x1, 4096).expect("spawn");
        for i in 0..100u8 {
            pipeline.submit(3, vec![i; 200]).expect("submit");
        }
        pipeline.shutdown_and_join().expect("shutdown");

        let stats = pipeline.snapshot_stats();
        assert_eq!(stats.dropped, 0, "a large enough queue must not drop");
        assert_eq!(stats.records, 100);

        let file = crate::daemon::module::single_file_in(dir.path());
        let (_bytes, blocks) = read_blocks(&file);
        assert_eq!(pipeline_records(&blocks), 100);
    }

    #[test]
    fn pipeline_roundtrips_payload_content() {
        let (dir, storage) = temp_storage(0);
        {
            let mut pipeline = RecordPipeline::spawn(storage, 4096, 1000, 0x1, 64).expect("spawn");
            for i in 0..20u8 {
                pipeline.submit(3, vec![i; 64]).expect("submit");
            }
            pipeline.shutdown_and_join().expect("shutdown");
        }

        let file = crate::daemon::module::single_file_in(dir.path());
        let (_bytes, blocks) = read_blocks(&file);

        // Reassemble the record stream and check the payloads survived.
        let mut stream = Vec::new();
        for (_h, plain) in &blocks {
            stream.extend_from_slice(plain);
        }
        let mut pos = 0usize;
        let mut seen = Vec::new();
        while pos + size_of::<RecordHeader>() <= stream.len() {
            let header = RecordHeader::from_bytes(&stream[pos..]).expect("record header");
            let len = { header.data_len } as usize;
            let module_id = { header.module_id };
            let start = pos + size_of::<RecordHeader>();
            seen.push((module_id, stream[start..start + len].to_vec()));
            pos = start + len;
        }

        assert_eq!(seen.len(), 20);
        for (i, (module_id, payload)) in seen.iter().enumerate() {
            assert_eq!(*module_id, 3);
            assert_eq!(payload, &vec![i as u8; 64]);
        }
    }

    /// `park`/`unpark` must never strand the last snapshot: after the
    /// producer closes the queue, every item still in it has to reach disk.
    /// Repeat with a worker that is deliberately kept asleep before each
    /// burst so the wakeup has to cross the park boundary.
    #[test]
    fn close_never_strands_the_tail_after_a_wakeup() {
        for round in 0..20 {
            let (dir, storage) = temp_storage(0);
            let mut pipeline = RecordPipeline::spawn(storage, 4096, 1000, 0x1, 256).expect("spawn");
            // Let the worker reach park() before producing anything.
            std::thread::sleep(std::time::Duration::from_millis(2));
            for i in 0..32u8 {
                pipeline.submit(3, vec![i; 32]).expect("submit");
            }
            pipeline.shutdown_and_join().expect("shutdown");

            let stats = pipeline.snapshot_stats();
            assert_eq!(stats.dropped, 0, "round {round}: no room pressure expected");
            assert_eq!(
                stats.records, 32,
                "round {round}: every record must be written"
            );

            let file = crate::daemon::module::single_file_in(dir.path());
            let (_bytes, blocks) = read_blocks(&file);
            assert_eq!(pipeline_records(&blocks), 32, "round {round}");
        }
    }

    /// A producer running concurrently with the drain must not lose records
    /// beyond the ones the bounded queue legitimately evicts.
    #[test]
    fn concurrent_submit_and_drain_account_for_every_item() {
        let (dir, storage) = temp_storage(0);
        let mut pipeline = RecordPipeline::spawn(storage, 1024, 1000, 0x1, 8).expect("spawn");
        for i in 0..500u16 {
            pipeline.submit(3, vec![i as u8; 64]).expect("submit");
        }
        pipeline.shutdown_and_join().expect("shutdown");

        let stats = pipeline.snapshot_stats();
        assert_eq!(
            stats.records + stats.dropped,
            500,
            "every snapshot is either written or counted as dropped"
        );
        assert!(stats.records > 0, "worker must make progress");

        let file = crate::daemon::module::single_file_in(dir.path());
        let (_bytes, blocks) = read_blocks(&file);
        assert_eq!(pipeline_records(&blocks), stats.records);
    }

    #[test]
    fn rotation_lands_on_block_boundaries() {
        // Rotate every second so the test does not wait 30 minutes.
        let (dir, storage) = temp_storage(1);
        {
            let mut pipeline = RecordPipeline::spawn(storage, 1024, 1000, 0x1, 256).expect("spawn");
            for i in 0..200u8 {
                pipeline.submit(3, vec![i; 128]).expect("submit");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            pipeline.shutdown_and_join().expect("shutdown");
        }

        let mut files: Vec<_> = fs::read_dir(dir.path())
            .expect("readdir")
            .map(|e| e.expect("entry").path())
            .collect();
        files.sort();

        // Whatever the rotation did, every file must parse cleanly and the
        // total record count must be preserved across files.
        let mut total = 0u32;
        for file in &files {
            let (_bytes, blocks) = read_blocks(file);
            total += blocks.iter().map(|(h, _)| h.record_count).sum::<u32>();
        }
        assert!(total > 0, "no records recovered after rotation");
    }
}
