// Block-framed (de)compression for recorded daemon data.
//
// A `.dat` file written with `FileHeader::version == 2` is a sequence of
// blocks rather than a bare record stream:
//
// ```text
// [FileHeader 32B][BlockHeader 32B][payload][BlockHeader 32B][payload]...
// ```
//
// Each block holds a run of records that were accumulated uncompressed and
// then compressed as a unit. The header is deliberately NOT compressed so
// replay can stream through it to build a tick index without decompressing
// anything (see `player.rs`), and it carries the first/last record timestamp
// so the index can be interpolated from the header alone.
//
// Payload may be stored uncompressed when lz4 cannot help (e.g. already
// random data). The block magic distinguishes the two cases, so a reader
// never has to guess.

use std::mem::size_of;

use anyhow::{Context, Result};

/// Block magic for an lz4-compressed payload.
const BLOCK_MAGIC_LZ4: &[u8; 4] = b"SBLK";
/// Block magic for a payload stored verbatim (compression did not pay off).
const BLOCK_MAGIC_RAW: &[u8; 4] = b"SRAW";

/// Size of a serialized [`BlockHeader`] in bytes.
pub const BLOCK_HEADER_SIZE: usize = size_of::<BlockHeader>();

/// Header of a compressed block (32 bytes, fixed size).
///
/// Mirrors the layout rules of `FileHeader`: `repr(C, packed)` plus raw
/// copies, so the on-disk form is stable and endianness-explicit.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct BlockHeader {
    /// Magic bytes: `b"SBLK"` (lz4) or `b"SRAW"` (stored verbatim).
    pub magic: [u8; 4],
    /// Payload size after decompression.
    pub uncompressed_len: u32,
    /// Payload size as stored on disk.
    pub compressed_len: u32,
    /// Number of records inside the block.
    pub record_count: u32,
    /// Timestamp of the first record in the block (unix millis).
    pub first_ts: u64,
    /// Timestamp of the last record in the block (unix millis).
    pub last_ts: u64,
}

impl BlockHeader {
    pub fn new(
        magic: [u8; 4],
        uncompressed_len: u32,
        compressed_len: u32,
        record_count: u32,
        first_ts: u64,
        last_ts: u64,
    ) -> Self {
        Self {
            magic,
            uncompressed_len,
            compressed_len,
            record_count,
            first_ts,
            last_ts,
        }
    }

    /// Whether the payload is lz4-compressed (`false` = stored verbatim).
    pub fn is_compressed(&self) -> bool {
        let magic = { self.magic };
        &magic == BLOCK_MAGIC_LZ4
    }

    pub fn to_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>()) }
    }

    /// Parse a header from the start of `data`, validating the magic.
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < size_of::<Self>() {
            return None;
        }
        let header: Self = unsafe { std::ptr::read_unaligned(data.as_ptr() as *const Self) };
        let magic = { header.magic };
        if &magic != BLOCK_MAGIC_LZ4 && &magic != BLOCK_MAGIC_RAW {
            return None;
        }
        Some(header)
    }
}

/// Accumulates records and emits them as compressed blocks.
///
/// The caller feeds already-framed records (a `RecordHeader` followed by its
/// payload). Once the uncompressed buffer reaches `threshold` a block is
/// emitted; [`BlockWriter::finish`] flushes a partial block.
pub struct BlockWriter {
    /// Records pending compression.
    buf: Vec<u8>,
    /// Records counted into the current block.
    record_count: u32,
    first_ts: u64,
    last_ts: u64,
    /// Uncompressed byte count that triggers an automatic flush.
    /// Clamped to at least 1 KiB in [`BlockWriter::new`]: the 32-byte block
    /// header plus weaker compression make smaller blocks a losing trade.
    threshold: usize,
    /// Scratch buffer reused across compressions to avoid per-block churn.
    scratch: Vec<u8>,
}

impl BlockWriter {
    pub fn new(threshold: usize) -> Self {
        Self {
            buf: Vec::with_capacity(threshold),
            record_count: 0,
            first_ts: 0,
            last_ts: 0,
            threshold: threshold.max(1024),
            scratch: Vec::new(),
        }
    }

    /// Whether a block is currently being accumulated.
    pub fn is_empty(&self) -> bool {
        self.record_count == 0
    }

    /// Append one framed record.
    ///
    /// Returns a serialized block (`BlockHeader` + payload) when the
    /// threshold is reached, otherwise `None`.
    pub fn push(&mut self, timestamp: u64, record_frame: &[u8]) -> Result<Option<Vec<u8>>> {
        if self.record_count == 0 {
            self.first_ts = timestamp;
        }
        self.last_ts = timestamp;

        self.buf.extend_from_slice(record_frame);
        self.record_count += 1;

        if self.buf.len() >= self.threshold {
            return self.take_block();
        }
        Ok(None)
    }

    /// Append one record supplied as separate header and payload slices.
    ///
    /// Same as [`BlockWriter::push`] but avoids materialising an
    /// intermediate framed buffer: both slices are copied straight into the
    /// block buffer.
    pub fn push_parts(
        &mut self,
        timestamp: u64,
        header: &[u8],
        payload: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        if self.record_count == 0 {
            self.first_ts = timestamp;
        }
        self.last_ts = timestamp;

        self.buf.extend_from_slice(header);
        self.buf.extend_from_slice(payload);
        self.record_count += 1;

        if self.buf.len() >= self.threshold {
            return self.take_block();
        }
        Ok(None)
    }

    /// Emit the current block even if the threshold has not been reached.
    ///
    /// Used on rotation and shutdown so block boundaries never straddle a
    /// file boundary. Returns `None` when nothing is buffered.
    pub fn finish(&mut self) -> Result<Option<Vec<u8>>> {
        if self.record_count == 0 {
            return Ok(None);
        }
        self.take_block()
    }

    /// Serialize and reset the pending block.
    fn take_block(&mut self) -> Result<Option<Vec<u8>>> {
        debug_assert!(self.record_count > 0);

        let uncompressed_len = self.buf.len();
        let record_count = self.record_count;
        let first_ts = self.first_ts;
        let last_ts = self.last_ts;

        // Compress into the scratch buffer. `compress_into` requires the
        // destination to be pre-sized to the worst case; the buffer is kept
        // across blocks so steady-state writes do not reallocate.
        let bound = lz4_flex::block::get_maximum_output_size(self.buf.len());
        if self.scratch.len() < bound {
            self.scratch.resize(bound, 0);
        }
        let compressed_len = lz4_flex::compress_into(&self.buf, &mut self.scratch)
            .context("lz4 compression failed")?;

        let (magic, payload): ([u8; 4], &[u8]) = if compressed_len < uncompressed_len {
            (BLOCK_MAGIC_LZ4_4, &self.scratch[..compressed_len])
        } else {
            (BLOCK_MAGIC_RAW_4, &self.buf[..])
        };

        let header = BlockHeader::new(
            magic,
            uncompressed_len as u32,
            payload.len() as u32,
            record_count,
            first_ts,
            last_ts,
        );

        let mut out = Vec::with_capacity(BLOCK_HEADER_SIZE + payload.len());
        out.extend_from_slice(header.to_bytes());
        out.extend_from_slice(payload);

        self.buf.clear();
        self.record_count = 0;
        self.first_ts = 0;
        self.last_ts = 0;

        Ok(Some(out))
    }
}

// `BlockHeader::magic` is `[u8; 4]`; these constants keep the array literals
// out of the hot path so `take_block` stays readable.
const BLOCK_MAGIC_LZ4_4: [u8; 4] = *BLOCK_MAGIC_LZ4;
const BLOCK_MAGIC_RAW_4: [u8; 4] = *BLOCK_MAGIC_RAW;

/// Decompresses a block payload.
pub fn decompress_block(header: &BlockHeader, payload: &[u8]) -> Result<Vec<u8>> {
    let uncompressed_len = { header.uncompressed_len } as usize;
    let compressed_len = { header.compressed_len } as usize;

    if payload.len() < compressed_len {
        anyhow::bail!(
            "truncated block payload: have {} bytes, header claims {}",
            payload.len(),
            compressed_len
        );
    }

    if !header.is_compressed() {
        return Ok(payload[..compressed_len].to_vec());
    }

    lz4_flex::decompress(&payload[..compressed_len], uncompressed_len)
        .context("lz4 decompression failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a framed record the way `DataRecorder` does:
    /// `[RecordHeader][payload]`.
    fn frame(timestamp: u64, module_id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&timestamp.to_le_bytes());
        out.push(module_id);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn decompress_all(writer: &mut BlockWriter) -> (BlockHeader, Vec<u8>) {
        let block = writer.finish().expect("finish").expect("non-empty block");
        let header = BlockHeader::from_bytes(&block).expect("valid header");
        let payload = &block[BLOCK_HEADER_SIZE..];
        let plain = decompress_block(&header, payload).expect("decompress");
        (header, plain)
    }

    #[test]
    fn header_size_is_stable() {
        assert_eq!(BLOCK_HEADER_SIZE, 32);
    }

    #[test]
    fn roundtrip_preserves_every_record() {
        let mut w = BlockWriter::new(1024 * 1024);
        let mut expected = Vec::new();
        for i in 0..50u64 {
            let payload = vec![i as u8; 64];
            let f = frame(1000 + i, (i % 10) as u8, &payload);
            expected.extend_from_slice(&f);
            assert!(w.push(1000 + i, &f).expect("push").is_none());
        }

        let (header, plain) = decompress_all(&mut w);
        assert_eq!({ header.record_count }, 50);
        assert_eq!({ header.first_ts }, 1000);
        assert_eq!({ header.last_ts }, 1049);
        assert_eq!(plain, expected, "records must survive unchanged");
    }

    #[test]
    fn threshold_emits_a_block_mid_stream() {
        // The writer clamps tiny thresholds, so exercise a realistic one.
        let mut w = BlockWriter::new(1024);
        let f = frame(1, 0, &[42u8; 100]);

        let mut emitted = 0;
        for _ in 0..42u64 {
            if w.push(1, &f).expect("push").is_some() {
                emitted += 1;
            }
        }
        // 42 frames of 113 bytes against a 1 KiB threshold: a block is
        // emitted every 10 frames, leaving 2 frames buffered.
        assert_eq!(emitted, 4, "one flush per 10 frames");
        assert!(
            w.finish().expect("finish").is_some(),
            "the buffered tail must still flush"
        );
        assert!(w.finish().expect("finish").is_none(), "nothing left");
    }

    #[test]
    fn finish_on_empty_block_returns_none() {
        let mut w = BlockWriter::new(1024);
        assert!(w.finish().expect("finish").is_none());
    }

    #[test]
    fn incompressible_data_is_stored_verbatim() {
        // Pseudo-random bytes that lz4 cannot shrink.
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut payload = Vec::with_capacity(4096);
        for _ in 0..4096 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            payload.push((seed >> 33) as u8);
        }

        let mut w = BlockWriter::new(1024 * 1024);
        let f = frame(7, 3, &payload);
        w.push(7, &f).expect("push");

        let (header, plain) = decompress_all(&mut w);
        assert!(
            !header.is_compressed(),
            "random data should fall back to raw storage"
        );
        assert_eq!(plain, f, "raw payload must still round-trip");
    }

    #[test]
    fn compressible_data_shrinks() {
        let mut w = BlockWriter::new(1024 * 1024);
        // Highly repetitive: one IRQ's sparse per-CPU data looks like this.
        let payload = vec![0u8; 8192];
        for i in 0..20u64 {
            w.push(i, &frame(i, 3, &payload)).expect("push");
        }

        let block = w.finish().expect("finish").expect("block");
        let header = BlockHeader::from_bytes(&block).expect("header");
        assert!(header.is_compressed());
        let ratio = { header.uncompressed_len } as f64 / { header.compressed_len } as f64;
        assert!(ratio > 10.0, "expected strong compression, got {ratio:.1}x");
    }

    #[test]
    fn corrupt_header_is_rejected() {
        assert!(BlockHeader::from_bytes(&[0u8; 8]).is_none(), "too short");

        let mut bad = [0u8; BLOCK_HEADER_SIZE];
        bad[..4].copy_from_slice(b"XXXX");
        assert!(BlockHeader::from_bytes(&bad).is_none(), "bad magic");
    }

    #[test]
    fn truncated_payload_is_reported_not_panicking() {
        let mut w = BlockWriter::new(1024 * 1024);
        w.push(1, &frame(1, 0, &[9u8; 512])).expect("push");
        let block = w.finish().expect("finish").expect("block");
        let header = BlockHeader::from_bytes(&block).expect("header");

        // Hand it only half the payload it claims.
        let cut = &block[BLOCK_HEADER_SIZE..BLOCK_HEADER_SIZE + 16];
        assert!(
            decompress_block(&header, cut).is_err(),
            "truncation must surface as an error"
        );
    }

    #[test]
    fn scratch_buffer_is_reused_across_blocks() {
        let mut w = BlockWriter::new(128);
        let f = frame(1, 0, &[7u8; 64]);
        for _ in 0..40 {
            let _ = w.push(1, &f).expect("push");
        }
        // If scratch grew per block it would be far larger than one block.
        assert!(
            w.scratch.capacity() < 64 * 1024,
            "scratch should stay bounded, got {}",
            w.scratch.capacity()
        );
    }
}
