// Parses embedded dict entries from the `.pmu` file using pread, one page at a time.

use anyhow::Result;

use crate::daemon::pmu::allocator::{DICT_ENTRY_MAGIC, FILENAME_MAGIC};
use crate::daemon::pmu::perf::MAX_CALLCHAIN_DEPTH;

use crate::daemon::pmu::view::state::DictEntry;

/// Result of parsing one page of entries.
pub struct PageParseResult {
    pub entries: Vec<DictEntry>,
    pub next_offset: u64,
    pub reached_eof: bool,
}

/// Parse up to `count` entries starting at `start_offset` within the dict region.
pub fn parse_page_forward(
    fd: i32,
    region_base: u64,
    region_size: u64,
    start_offset: u64,
    count: usize,
) -> Result<PageParseResult> {
    let region_size = region_size as usize;
    let mut entries: Vec<DictEntry> = Vec::with_capacity(count);
    let mut file_pos = start_offset as usize;

    if file_pos >= region_size {
        return Ok(PageParseResult {
            entries,
            next_offset: start_offset,
            reached_eof: true,
        });
    }

    // 4 MB sliding window for scanning the embedded dict region.
    const WINDOW_SIZE: usize = 4 * 1024 * 1024;
    let buf_cap = WINDOW_SIZE.min(region_size - file_pos);
    let mut buf: Vec<u8> = vec![0u8; buf_cap];

    let mut buf_start: usize = file_pos;
    let mut buf_valid: usize;

    // Prefetch
    unsafe {
        libc::posix_fadvise(
            fd,
            (region_base + file_pos as u64) as libc::off_t,
            buf_cap as libc::off_t,
            libc::POSIX_FADV_WILLNEED,
        );
    }

    // Initial fill
    let read = unsafe {
        libc::pread(
            fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf_cap,
            (region_base + file_pos as u64) as libc::off_t,
        )
    };
    if read <= 0 {
        return Ok(PageParseResult {
            entries,
            next_offset: file_pos as u64,
            reached_eof: true,
        });
    }
    buf_valid = read as usize;

    while entries.len() < count && file_pos + 4 <= region_size {
        let buf_off = file_pos - buf_start;

        // Refill buffer when near the end
        if buf_off + 2048 > buf_valid && file_pos + 2048 < region_size {
            let tail = buf_valid - buf_off;
            buf.copy_within(buf_off..buf_off + tail, 0);
            buf_start = file_pos;
            let want = buf_cap.min(region_size - file_pos) - tail;
            let read_off = region_base + (file_pos + tail) as u64;
            let read = unsafe {
                libc::pread(
                    fd,
                    buf[tail..tail + want].as_mut_ptr() as *mut libc::c_void,
                    want,
                    read_off as libc::off_t,
                )
            };
            if read <= 0 {
                break; // I/O error or truncated file — stop scanning
            }
            buf_valid = tail + read as usize;
            continue;
        }

        if buf_off + 4 > buf_valid {
            break;
        }

        let first_u32 = u32::from_ne_bytes(buf[buf_off..buf_off + 4].try_into().unwrap());

        let entry_offset = file_pos as u64;

        match first_u32 {
            DICT_ENTRY_MAGIC => {
                if buf_off + 16 > buf_valid {
                    break;
                }
                let nr = u32::from_ne_bytes(buf[buf_off + 4..buf_off + 8].try_into().unwrap());
                if nr == 0 || nr > MAX_CALLCHAIN_DEPTH as u32 {
                    // For nr == 0: skip the 16-byte header (magic+nr+fp)
                    // For nr > MAX: skip entire entry if it fits, else just header
                    let skip = if nr == 0 {
                        16
                    } else {
                        let full_size = 16 + (nr as usize) * 8;
                        if file_pos + full_size <= region_size {
                            full_size
                        } else {
                            16
                        }
                    };
                    entries.push(DictEntry::Unknown {
                        offset: entry_offset,
                        magic: first_u32,
                    });
                    file_pos += skip;
                    continue;
                }
                let fingerprint =
                    u64::from_ne_bytes(buf[buf_off + 8..buf_off + 16].try_into().unwrap());
                let slot_size = 16 + (nr as usize) * 8;
                if buf_off + slot_size > buf_valid {
                    if file_pos + slot_size > region_size {
                        break;
                    }
                    // Force refill
                    let tail = buf_valid - buf_off;
                    buf.copy_within(buf_off..buf_off + tail, 0);
                    buf_start = file_pos;
                    let want = buf_cap.min(region_size - file_pos) - tail;
                    let read_off = region_base + (file_pos + tail) as u64;
                    let read = unsafe {
                        libc::pread(
                            fd,
                            buf[tail..tail + want].as_mut_ptr() as *mut libc::c_void,
                            want,
                            read_off as libc::off_t,
                        )
                    };
                    if read <= 0 {
                        break; // I/O error or truncated file — stop scanning
                    }
                    buf_valid = tail + read as usize;
                    continue;
                }
                let ips: Vec<u64> = buf[buf_off + 16..buf_off + slot_size]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|&b| u64::from_ne_bytes(b))
                    .collect();
                entries.push(DictEntry::Callchain {
                    offset: entry_offset,
                    fingerprint,
                    nr,
                    ips,
                });
                file_pos += slot_size;
            }
            FILENAME_MAGIC => {
                if buf_off + 16 > buf_valid {
                    break;
                }
                let len =
                    u32::from_ne_bytes(buf[buf_off + 4..buf_off + 8].try_into().unwrap()) as usize;
                // Guard against corrupted len that would exceed buffer capacity
                if len > WINDOW_SIZE - 16 {
                    entries.push(DictEntry::Unknown {
                        offset: entry_offset,
                        magic: first_u32,
                    });
                    file_pos += 8;
                    continue;
                }
                let fingerprint =
                    u64::from_ne_bytes(buf[buf_off + 8..buf_off + 16].try_into().unwrap());
                let slot_size = (16 + len + 7) & !7;
                if buf_off + slot_size > buf_valid {
                    if file_pos + slot_size > region_size {
                        break;
                    }
                    let tail = buf_valid - buf_off;
                    buf.copy_within(buf_off..buf_off + tail, 0);
                    buf_start = file_pos;
                    let want = buf_cap.min(region_size - file_pos) - tail;
                    let read_off = region_base + (file_pos + tail) as u64;
                    let read = unsafe {
                        libc::pread(
                            fd,
                            buf[tail..tail + want].as_mut_ptr() as *mut libc::c_void,
                            want,
                            read_off as libc::off_t,
                        )
                    };
                    if read <= 0 {
                        break; // I/O error or truncated file — stop scanning
                    }
                    buf_valid = tail + read as usize;
                    continue;
                }
                let raw_bytes = &buf[buf_off + 16..buf_off + 16 + len];
                let name =
                    String::from_utf8_lossy(raw_bytes.strip_suffix(&[0]).unwrap_or(raw_bytes))
                        .to_string();
                entries.push(DictEntry::Filename {
                    offset: entry_offset,
                    fingerprint,
                    name,
                });
                file_pos += slot_size;
            }
            _ => {
                // Unknown magic — record and skip 8 bytes
                entries.push(DictEntry::Unknown {
                    offset: entry_offset,
                    magic: first_u32,
                });
                file_pos += 8;
            }
        }
    }

    let reached_eof = file_pos + 4 > region_size;

    Ok(PageParseResult {
        entries,
        next_offset: file_pos as u64,
        reached_eof,
    })
}
