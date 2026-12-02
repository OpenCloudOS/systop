// Compact encoders for recorded per-CPU payloads.
//
// `.dat` files are written once per tick and are dominated by per-CPU
// vectors: on a 768-core host a single IRQ carries 768 `u64` counters and
// `/proc/interrupts` holds hundreds of IRQs. Almost all of those slots are
// zero because IRQs are affine to a small set of CPUs, so the dense layout
// spends megabytes per tick to store a few hundred meaningful numbers.
//
// Two encoders live here:
//   * `varint` — LEB128, so small counters take 1-2 bytes instead of 8.
//   * `sparse` — keeps only the non-zero slots of a `Vec<u64>`.
//
// Both are self-contained: a payload encoded here can be decoded without any
// cross-tick state, so replay can still seek to an arbitrary tick.

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};

/// Serialize a collector snapshot with the bincode 1.3 fixint wire format.
///
/// Recorded .dat files depend on this exact encoding; do not switch to
/// `bincode::options()` (varint) or bincode 2.x.
///
/// Only the `top` collectors consume this helper, so builds without that
/// feature would otherwise report it as dead code.
#[cfg_attr(not(feature = "top"), allow(dead_code))]
pub(crate) fn write_snapshot<T: Serialize>(value: &T) -> Option<Vec<u8>> {
    bincode::serialize(value).ok()
}

/// Restore a snapshot written by [`write_snapshot`].
#[cfg_attr(not(feature = "top"), allow(dead_code))]
pub(crate) fn read_snapshot<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    bincode::deserialize(data).context("invalid module snapshot payload")
}

/// Write `value` to `out` in LEB128 form.
pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Read a LEB128 value from `src`, advancing `cur`.
///
/// Returns `None` on truncated or over-long input.
pub fn get_varint(src: &[u8], cur: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *src.get(*cur)?;
        *cur += 1;
        result |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
        // A u64 needs at most 10 groups; anything longer is malformed.
        if shift >= 70 {
            return None;
        }
    }
}

/// Encode `values`, dropping the zero slots.
///
/// Layout: `count:varint` followed by `count` pairs of `index:varint`,
/// `value:varint`.
pub fn encode_sparse(values: &[u64]) -> Vec<u8> {
    let non_zero = values.iter().filter(|v| **v != 0).count();
    let mut out = Vec::with_capacity(non_zero * 4 + 8);
    put_varint(&mut out, non_zero as u64);
    for (idx, &value) in values.iter().enumerate() {
        if value != 0 {
            put_varint(&mut out, idx as u64);
            put_varint(&mut out, value);
        }
    }
    out
}

/// Decode a vector produced by [`encode_sparse`] into `len` slots.
pub fn decode_sparse(src: &[u8], cur: &mut usize, len: usize) -> Option<Vec<u64>> {
    let count = get_varint(src, cur)? as usize;
    // Guard against a corrupt count forcing a huge allocation.
    if count > len {
        return None;
    }
    let mut out = vec![0u64; len];
    for _ in 0..count {
        let idx = get_varint(src, cur)? as usize;
        let value = get_varint(src, cur)?;
        if idx < len {
            out[idx] = value;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for value in [
            0u64,
            1,
            127,
            128,
            300,
            16_383,
            16_384,
            u32::MAX as u64,
            u64::MAX,
        ] {
            let mut buf = Vec::new();
            put_varint(&mut buf, value);
            let mut cur = 0;
            assert_eq!(get_varint(&buf, &mut cur), Some(value), "value {value}");
            assert_eq!(cur, buf.len(), "value {value} must consume all bytes");
        }
    }

    #[test]
    fn varint_is_compact_for_small_values() {
        let mut buf = Vec::new();
        put_varint(&mut buf, 5);
        assert_eq!(buf.len(), 1);
        put_varint(&mut buf, 1000);
        assert_eq!(buf.len(), 3);
    }

    #[test]
    fn sparse_roundtrip_keeps_positions() {
        let mut values = vec![0u64; 768];
        values[0] = 1;
        values[17] = 42;
        values[767] = u64::MAX;

        let encoded = encode_sparse(&values);
        // 3 non-zero slots instead of 768 * 8 bytes.
        assert!(encoded.len() < 32, "encoded too large: {}", encoded.len());

        let mut cur = 0;
        let decoded = decode_sparse(&encoded, &mut cur, 768).expect("decode");
        assert_eq!(decoded, values);
    }

    #[test]
    fn sparse_handles_all_zero() {
        let encoded = encode_sparse(&vec![0u64; 256]);
        let mut cur = 0;
        let decoded = decode_sparse(&encoded, &mut cur, 256).expect("decode");
        assert_eq!(decoded, vec![0u64; 256]);
    }

    #[test]
    fn sparse_rejects_corrupt_count() {
        // Claims 10 entries but the buffer holds none — must not allocate or panic.
        let mut buf = Vec::new();
        put_varint(&mut buf, 10);
        let mut cur = 0;
        assert!(decode_sparse(&buf, &mut cur, 4).is_none());
    }

    #[test]
    fn sparse_compression_ratio_on_affine_irq() {
        // Mirrors a 768-core host where an IRQ is affine to 4 CPUs.
        let mut values = vec![0u64; 768];
        for cpu in [3u64, 4, 5, 6] {
            values[cpu as usize] = 1234;
        }
        let encoded = encode_sparse(&values);
        let dense = 768 * 8;
        assert!(
            encoded.len() * 20 < dense,
            "expected >20x compression, got {} bytes vs {dense}",
            encoded.len()
        );
    }
}
