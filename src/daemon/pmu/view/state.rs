// Dict-region entry types shared by PMU viewers.

/// A single parsed dict entry for display.
#[derive(Debug, Clone)]
pub enum DictEntry {
    Callchain {
        /// Byte offset within the dict region (0-based from region start).
        offset: u64,
        fingerprint: u64,
        nr: u32,
        ips: Vec<u64>,
    },
    Filename {
        offset: u64,
        fingerprint: u64,
        name: String,
    },
    Unknown {
        offset: u64,
        magic: u32,
    },
}

impl DictEntry {
    /// Format this entry as a single display line.
    pub fn display_line(&self, global_index: u64, max_width: u16) -> String {
        let raw = match self {
            DictEntry::Callchain {
                fingerprint,
                nr,
                ips,
                ..
            } => {
                let first_ip = ips.first().copied().unwrap_or(0);
                format!(
                    "#{:<6} [CHAIN]  fp={:#018x}  nr={:<3} ips=[{:#x}...]",
                    global_index, fingerprint, nr, first_ip
                )
            }
            DictEntry::Filename {
                fingerprint, name, ..
            } => {
                format!(
                    "#{:<6} [FNAME]  {:?}  fp={:#018x}",
                    global_index, name, fingerprint
                )
            }
            DictEntry::Unknown { offset, magic } => {
                format!(
                    "#{:<6} [UNKNOWN] magic={:#010x} @offset={:#x}",
                    global_index, magic, offset
                )
            }
        };
        if raw.len() > max_width as usize {
            // Safe truncation that respects char boundaries
            let mut end = max_width as usize;
            while end > 0 && !raw.is_char_boundary(end) {
                end -= 1;
            }
            raw[..end].to_string()
        } else {
            raw
        }
    }
}

/// Viewer state holding file metadata, pagination, and current page data.
pub struct ViewerState {
    pub file_path: String,
    pub file_size: u64,

    /// File descriptor for pread calls.
    pub fd: i32,
    /// Start of dict data region within file.
    pub dict_region_offset: u64,
    /// Size of dict data region.
    pub dict_region_size: u64,

    // --- Pagination ---
    /// page_offsets[i] = byte offset (within dict region, 0-based) of page i's first entry.
    pub page_offsets: Vec<u64>,
    /// Number of entries actually on each loaded page (for correct global indexing).
    pub page_entry_counts: Vec<usize>,
    /// Current page index into page_offsets.
    pub current_page: usize,
    /// Number of entries per page (computed from terminal height).
    pub entries_per_page: usize,

    // --- Current page data ---
    pub current_entries: Vec<DictEntry>,
    /// Global entry index of the first entry on the current page.
    pub global_entry_start: u64,
    /// Cursor position within current page (0..current_entries.len()-1).
    pub cursor_pos: usize,

    // --- EOF ---
    pub reached_eof: bool,
}

impl ViewerState {
    /// Navigate to the next page. Returns true if page changed.
    pub fn next_page(&mut self) -> bool {
        if self.reached_eof && self.current_page >= self.page_offsets.len() - 1 {
            return false;
        }
        if self.current_page + 1 < self.page_offsets.len() {
            self.current_page += 1;
            self.cursor_pos = 0;
            true
        } else {
            false
        }
    }

    /// Navigate to the previous page. Returns true if page changed.
    pub fn prev_page(&mut self) -> bool {
        if self.current_page == 0 {
            return false;
        }
        self.current_page -= 1;
        self.cursor_pos = 0;
        true
    }

    /// Move cursor down. If past end of page, trigger next page.
    pub fn cursor_down(&mut self) -> bool {
        if self.current_entries.is_empty() {
            return false;
        }
        if self.cursor_pos + 1 < self.current_entries.len() {
            self.cursor_pos += 1;
            true
        } else {
            self.next_page()
        }
    }

    /// Move cursor up. If past start of page, trigger prev page.
    pub fn cursor_up(&mut self) -> bool {
        if self.cursor_pos > 0 {
            self.cursor_pos -= 1;
            true
        } else if self.current_page > 0 {
            if self.prev_page() {
                self.cursor_pos = usize::MAX; // sentinel; caller sets after re-parse
                true
            } else {
                false
            }
        } else {
            false
        }
    }
}
