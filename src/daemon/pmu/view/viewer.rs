use std::collections::HashSet;
use std::io;
use std::path::Path;

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, List, ListItem, Paragraph, Row, Table, Wrap};
use ratatui::{Frame, Terminal};

use crate::daemon::pmu::core::pmu_file::{
    FileLayout, PmuFile, PmuFileHeader, RING_SAMPLE_SLOT_SIZE, RingSampleSlot,
};
use crate::daemon::pmu::perf::MAX_CALLCHAIN_DEPTH;
use crate::daemon::pmu::task_event_index::{MmapSlot, TaskRecord as PidRecord};
use crate::daemon::pmu::util::{format_ktime, parse_time_spec};
use crate::daemon::pmu::view::parser::parse_page_forward;
use crate::daemon::pmu::view::state::DictEntry;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Header,
    ChunkIndex(u32),
    Ring(u32),
    Region,
    Dict,
}

#[derive(Clone)]
struct Section {
    name: String,
    offset: u64,
    size: u64,
    kind: SectionKind,
}

#[derive(Default)]
struct DictPage {
    offsets: Vec<u64>,
    counts: Vec<usize>,
    page: usize,
    entries: Vec<DictEntry>,
    global_start: u64,
    eof: bool,
    expanded_offsets: HashSet<u64>,
}

#[derive(Default)]
struct RingFocus {
    chunk: Option<u64>,
    start_slot: u64,
    message: String,
}

/// Generic browsable page for any region section (task-records, hash tables, etc.).
#[derive(Default)]
struct RegionPage {
    /// Human-readable display lines for the current slice of entries.
    lines: Vec<String>,
    table_header: Vec<&'static str>,
    table_rows: Vec<Vec<String>>,
    /// Per-generation buckets of task records. `gen_rows[g]` holds every
    /// populated record whose slot modulo `generation_depth` equals `g`.
    /// Only populated for the `task-records` section; `table_rows` mirrors
    /// the selected generation so existing navigation/scroll code is reused.
    gen_rows: Vec<Vec<Vec<String>>>,
    /// Populated record count per generation (for progress display).
    gen_totals: Vec<u64>,
    /// Total number of entries in the region (for progress display).
    total_entries: u64,
    /// Current scroll position (entry index of the first displayed line).
    scroll: usize,
    /// Whether the region has been loaded at least once.
    loaded: bool,
}

/// Paginated chunk-index viewer state.
#[derive(Default)]
struct ChunkPage {
    /// First chunk index currently displayed.
    start_idx: u64,
    /// Number of chunks per page.
    page_size: usize,
    /// Parsed chunk entries for the current page.
    entries: Vec<ChunkHit>,
    /// Cursor within current page (0..entries.len()-1).
    cursor: usize,
}

#[derive(Default)]
struct SectionState {
    loading: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMode {
    None,
    Time,
}

#[derive(Clone, Copy)]
struct ChunkHit {
    idx: u64,
    first: u64,
    last: u64,
}

const HELP_TEXT: &str =
    "Tab/←/→ section | j/k row | d/u half-page | Space/b page | G tail | q quit";
const MAX_CHUNK_INDEX_PROBES: u64 = 4096;
const LOCAL_CHUNK_REFINE_PROBES: u64 = 512;
const HEAD_CHUNK_PROBES: u64 = 512;
const TAIL_CHUNK_PROBES: u64 = 512;

impl ChunkHit {
    fn distance_to(self, target: u64) -> u64 {
        if target < self.first {
            self.first - target
        } else {
            target.saturating_sub(self.last)
        }
    }

    fn into_tuple(self) -> (u64, u64, u64) {
        (self.idx, self.first, self.last)
    }
}

struct App {
    path: String,
    fd: i32,
    header: PmuFileHeader,
    sections: Vec<Section>,
    selected: usize,
    rows: usize,
    /// Selected generation tab within the `task-records` section
    /// (records are stored as `pid * generation_depth + generation`).
    gen_tab: usize,
    cursor: usize,
    dict: DictPage,
    ring: RingFocus,
    chunk_page: ChunkPage,
    region_page: RegionPage,
    section_state: SectionState,
    input_mode: InputMode,
    input: String,
    status: String,
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

pub fn run_pmu_viewer(path: &Path) -> Result<()> {
    let pmu_file = PmuFile::open_readonly(path)
        .with_context(|| format!("failed to open PMU file: {}", path.display()))?;
    let sections = build_sections(pmu_file.layout());
    if sections.is_empty() {
        anyhow::bail!("PMU file has no browsable sections: {}", path.display());
    }

    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    let rows = terminal.size()?.height.saturating_sub(10).max(1) as usize;
    let mut app = App {
        path: path.display().to_string(),
        fd: pmu_file.raw_fd(),
        header: *pmu_file.header(),
        sections,
        selected: 0,
        rows,
        gen_tab: 0,
        cursor: 0,
        dict: DictPage::default(),
        ring: RingFocus::default(),
        chunk_page: ChunkPage::default(),
        region_page: RegionPage::default(),
        section_state: SectionState::default(),
        input_mode: InputMode::None,
        input: String::new(),
        status: String::from("ready"),
    };
    load_section(&mut app);

    loop {
        terminal.draw(|f| render(f, &app))?;
        match event::read()? {
            Event::Key(key) if handle_key(&mut app, key)? => break,
            Event::Resize(_, h) => {
                app.rows = (h as usize).saturating_sub(10).max(1);
                reset_view(&mut app);
                load_section(&mut app);
            }
            _ => {}
        }
    }
    terminal.show_cursor()?;
    Ok(())
}

fn build_sections(layout: &FileLayout) -> Vec<Section> {
    let mut out = Vec::new();
    push(
        &mut out,
        "header",
        layout.header_offset,
        layout.header_size,
        SectionKind::Header,
    );
    for node in 0..layout.num_numa_nodes {
        if layout.chunk_index_offset != 0 && layout.chunk_index_stride != 0 {
            push(
                &mut out,
                &format!("chunk:n{}", node),
                layout.chunk_index_offset + node as u64 * layout.chunk_index_stride,
                layout.chunk_index_stride,
                SectionKind::ChunkIndex(node),
            );
        }
        push(
            &mut out,
            &format!("ring:n{}", node),
            layout.ring_buffers_offset + node as u64 * layout.ring_buffer_stride,
            layout.ring_buffer_stride,
            SectionKind::Ring(node),
        );
    }
    push(
        &mut out,
        "task-events",
        layout.task_event_offset,
        layout.task_event_size,
        SectionKind::Region,
    );
    push(
        &mut out,
        "task-pid-hash",
        layout.task_index_ht_offset,
        layout.task_index_ht_size,
        SectionKind::Region,
    );
    push(
        &mut out,
        "task-records",
        layout.task_index_records_offset,
        layout.task_index_records_size,
        SectionKind::Region,
    );
    push(
        &mut out,
        "task-mmap",
        layout.task_index_mmap_offset,
        layout.task_index_mmap_size,
        SectionKind::Region,
    );
    push(
        &mut out,
        "callchain-dict",
        layout.callchain_dict_region_offset,
        layout.callchain_dict_region_size,
        SectionKind::Dict,
    );
    push(
        &mut out,
        "metadata-filename",
        layout.metadata_filename_region_offset,
        layout.metadata_filename_region_size,
        SectionKind::Dict,
    );
    out
}

fn push(out: &mut Vec<Section>, name: &str, offset: u64, size: u64, kind: SectionKind) {
    if size != 0 || kind == SectionKind::Header {
        out.push(Section {
            name: name.to_string(),
            offset,
            size,
            kind,
        });
    }
}

fn handle_key(app: &mut App, key: KeyEvent) -> Result<bool> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Ok(true);
    }
    if app.input_mode != InputMode::None {
        return handle_input(app, key);
    }
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return Ok(true),
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => switch_section(app, 1)?,
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => switch_section(app, -1)?,
        KeyCode::Down | KeyCode::Char('j') => move_down(app)?,
        KeyCode::Up | KeyCode::Char('k') => move_up(app)?,
        KeyCode::PageDown | KeyCode::Char(' ') => page_down(app)?,
        KeyCode::PageUp | KeyCode::Char('b') => page_up(app)?,
        KeyCode::Char('d') => half_page_down(app)?,
        KeyCode::Char('u') => half_page_up(app)?,
        KeyCode::Char('g') => start_time_input(app),
        KeyCode::Char('[') => switch_generation(app, -1)?,
        KeyCode::Char(']') => switch_generation(app, 1)?,
        KeyCode::Enter => toggle_dict_ips(app),
        KeyCode::Char('G') | KeyCode::End => jump_tail(app)?,
        _ => {}
    }
    Ok(false)
}

fn handle_input(app: &mut App, key: KeyEvent) -> Result<bool> {
    match key.code {
        KeyCode::Esc => {
            app.input_mode = InputMode::None;
            app.input.clear();
            app.status = String::from("input cancelled");
        }
        KeyCode::Enter => {
            let input = app.input.trim().to_string();
            let mode = app.input_mode;
            app.input_mode = InputMode::None;
            app.input.clear();
            match mode {
                InputMode::Time => jump_time(app, &input)?,
                InputMode::None => {}
            }
        }
        KeyCode::Backspace => {
            app.input.pop();
        }
        KeyCode::Char(c) => app.input.push(c),
        _ => {}
    }
    Ok(false)
}

fn switch_section(app: &mut App, delta: isize) -> Result<()> {
    let len = app.sections.len() as isize;
    app.selected = (app.selected as isize + delta).rem_euclid(len) as usize;
    reset_view(app);
    load_section(app);
    if app.section_state.error.is_none() {
        app.status = format!(
            "section: {} ({}/{})",
            app.section().name,
            app.selected + 1,
            app.sections.len()
        );
    }
    Ok(())
}

/// Cycle the generation tab within the `task-records` section. Records are
/// stored as `pid * generation_depth + generation`, so each generation is a
/// distinct slice of the same array; `[` / `]` step between them.
fn switch_generation(app: &mut App, delta: isize) -> Result<()> {
    if app.section().name != "task-records" || app.region_page.gen_rows.is_empty() {
        app.status = String::from("generation tabs are only available in the task-records section");
        return Ok(());
    }
    let depth = app.region_page.gen_rows.len();
    if depth <= 1 {
        app.status = String::from("task-records has only one generation");
        return Ok(());
    }
    let gt = ((app.gen_tab as isize + delta).rem_euclid(depth as isize)) as usize;
    app.gen_tab = gt;
    app.region_page.table_rows = app.region_page.gen_rows[gt].clone();
    app.region_page.total_entries = app.region_page.gen_totals[gt];
    app.region_page.scroll = 0;
    app.status = format!("generation {} / {}", gt, depth - 1);
    Ok(())
}

fn reset_view(app: &mut App) {
    app.cursor = 0;
    app.gen_tab = 0;
    app.dict = DictPage::default();
    app.ring = RingFocus::default();
    app.chunk_page = ChunkPage::default();
    app.region_page = RegionPage::default();
    app.section_state = SectionState::default();
}

fn load_section(app: &mut App) {
    app.section_state.loading = true;
    app.section_state.error = None;
    if let Err(e) = load_section_inner(app) {
        app.section_state.error = Some(e.to_string());
        app.status = format!("section load failed: {}", e);
    }
    app.section_state.loading = false;
}

fn load_section_inner(app: &mut App) -> Result<()> {
    match app.section().kind {
        SectionKind::Dict => load_dict_page(app),
        SectionKind::Ring(node) => {
            match first_chunk(app, node)? {
                Some((idx, first, last)) => {
                    set_ring_start_for_chunk(app, node, idx);
                    app.ring.message = format!("head chunk {}: {}..{} ns", idx, first, last);
                }
                None if chunk_range(app, node).is_some() => {
                    app.ring.start_slot = 0;
                    app.ring.message = String::from("no indexed samples found");
                }
                None => {
                    app.ring.chunk = Some(0);
                    app.ring.start_slot = 0;
                    app.ring.message =
                        String::from("showing ring start; no chunk availability index available");
                }
            }
            Ok(())
        }
        SectionKind::ChunkIndex(node) => {
            app.chunk_page.start_idx = 0;
            app.chunk_page.page_size = app.rows.saturating_sub(7).max(1);
            refresh_chunk_page(app, node)?;
            Ok(())
        }
        SectionKind::Region => {
            load_region_page(app)?;
            Ok(())
        }
        SectionKind::Header => {
            load_header_page(app);
            Ok(())
        }
    }
}

fn load_dict_page(app: &mut App) -> Result<()> {
    let section = app.section().clone();
    if app.dict.offsets.is_empty() {
        app.dict.offsets.push(0);
    }
    let start = app.dict.offsets[app.dict.page];
    let page = parse_page_forward(app.fd, section.offset, section.size, start, app.rows)?;
    app.dict.global_start = app
        .dict
        .counts
        .iter()
        .take(app.dict.page)
        .map(|&n| n as u64)
        .sum();
    app.dict.entries = page.entries;
    app.dict.eof = page.reached_eof;
    if app.dict.page == app.dict.counts.len() {
        app.dict.counts.push(app.dict.entries.len());
    } else {
        app.dict.counts[app.dict.page] = app.dict.entries.len();
    }
    if app.dict.page + 1 >= app.dict.offsets.len() && !page.reached_eof {
        app.dict.offsets.push(page.next_offset);
    }
    if !app.dict.entries.is_empty() && app.cursor >= app.dict.entries.len() {
        app.cursor = app.dict.entries.len() - 1;
    }
    Ok(())
}

// ============================================================================
// Region page loader (task-records, metadata-hash, task-mmap)
// ============================================================================

fn load_header_page(app: &mut App) {
    app.region_page.lines = format!("{:#?}", app.header)
        .lines()
        .map(str::to_string)
        .collect();
    app.region_page.table_header.clear();
    app.region_page.table_rows.clear();
    app.region_page.total_entries = app.region_page.lines.len() as u64;
    app.region_page.scroll = 0;
    app.region_page.loaded = true;
    app.status = format!("header: {} fields/lines", app.region_page.total_entries);
}

fn load_region_page(app: &mut App) -> Result<()> {
    let section = app.section().clone();
    app.region_page.lines.clear();
    app.region_page.table_header.clear();
    app.region_page.table_rows.clear();
    app.region_page.scroll = 0;

    match section.name.as_str() {
        "task-records" => load_pid_records(app, section.offset, section.size)?,
        "task-mmap" => load_mmap_slots(app, section.offset, section.size)?,
        "task-events" => load_task_events_region(app, section.offset, section.size)?,
        "task-pid-hash" => {
            // Deprecated region — always 0-sized, but defensive
            app.region_page
                .lines
                .push("PID hash table is deprecated (always empty)".into());
        }
        _ => {
            app.region_page.lines.push(format!(
                "section={} offset={:#x} size={} bytes",
                section.name, section.offset, section.size
            ));
            app.region_page
                .lines
                .push("detail browsing is not implemented for this section yet".into());
        }
    }
    app.region_page.loaded = true;
    app.status = format!(
        "{}: {} entries",
        section.name, app.region_page.total_entries
    );
    Ok(())
}

/// Load PID record array (TaskRecord, 64B each).
///
/// Records are indexed by `pid * generation_depth + generation`, so the array
/// is sparse: a task with PID N lives at slot `N * generation_depth`, spread
/// across a region that can be gigabytes. Showing only the first `rows*2`
/// slots therefore hides every task whose PID exceeds a handful — the old
/// behaviour made the section look like it held a single record. We scan the
/// whole region once and surface only populated records (`id != 0`), which
/// the existing scroll/paging model already supports.
fn load_pid_records(app: &mut App, offset: u64, size: u64) -> Result<()> {
    app.region_page.table_header = vec![
        "id",
        "tgid",
        "ppid",
        "status",
        "exec",
        "kind",
        "fork time",
        "exit time",
        "ord",
        "comm",
    ];

    let record_size = std::mem::size_of::<PidRecord>() as u64;
    if record_size == 0 {
        return Ok(());
    }
    let count = size / record_size;
    let gen_depth = app.header.task_pid_generation_depth.max(1) as u64;
    app.region_page.gen_rows = vec![Vec::new(); gen_depth as usize];
    app.region_page.gen_totals = vec![0u64; gen_depth as usize];

    // Bound row count so a pathologically busy host can't exhaust memory; the
    // real populated count is still reported via `gen_totals`.
    const MAX_ROWS: usize = 200_000;
    let mut collected = 0usize;

    // Read in fixed-size chunks to avoid a multi-GB buffer for the whole region.
    let chunk_records = 4 * 1024usize; // 256 KiB of 64B records
    let chunk_bytes = chunk_records * record_size as usize;
    let mut buf = vec![0u8; chunk_bytes];

    let mut slot = 0u64;
    while slot < count {
        let n = (count - slot).min(chunk_records as u64) as usize;
        let bytes = n * record_size as usize;
        let read = unsafe {
            libc::pread(
                app.fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                bytes,
                (offset + slot * record_size) as libc::off_t,
            )
        };
        let got = (read.max(0) as usize / record_size as usize).min(n);
        if got == 0 {
            break;
        }
        for i in 0..got {
            let b = &buf[i * record_size as usize..(i + 1) * record_size as usize];
            let rec: PidRecord = unsafe { std::ptr::read(b.as_ptr() as *const PidRecord) };
            if rec.id == 0 {
                continue;
            }
            // Records are laid out as `pid * generation_depth + generation`,
            // so the generation of a slot is `slot % generation_depth`. Bucket
            // each populated record by its generation to drive the per-gen tabs.
            let generation = (slot + i as u64) % gen_depth;
            app.region_page.gen_totals[generation as usize] += 1;
            if collected >= MAX_ROWS {
                continue;
            }
            collected += 1;
            let comm = String::from_utf8_lossy(&rec.comm)
                .trim_end_matches('\0')
                .to_string();
            let status = if rec.is_active() { "active" } else { "exited" };
            let exec = if rec.has_exec() { "exec" } else { "-" };
            let kind = if rec.is_main_thread() {
                "main"
            } else {
                "thread"
            };
            // fork/exit times are stored as wall-clock (CLOCK_REALTIME) ns. A
            // zero value means "before all events" (fork, /proc snapshot) or
            // "still alive" (exit), which is not a real timestamp.
            let fork_str = if rec.fork_time_ns == 0 {
                "-".to_string()
            } else {
                format_ktime(rec.fork_time_ns)
            };
            let exit_str = if rec.exit_time_ns == 0 {
                "-".to_string()
            } else {
                format_ktime(rec.exit_time_ns)
            };
            app.region_page.gen_rows[generation as usize].push(vec![
                rec.id.to_string(),
                rec.tgid.to_string(),
                rec.ppid.to_string(),
                status.to_string(),
                exec.to_string(),
                kind.to_string(),
                fork_str,
                exit_str,
                rec.creation_order.to_string(),
                comm,
            ]);
        }
        slot += got as u64;
    }

    // Mirror the selected generation into `table_rows` so the existing
    // scroll/paging/navigation code is reused unchanged.
    let gt = (app.gen_tab as u64 % gen_depth) as usize;
    app.region_page.table_rows = app.region_page.gen_rows[gt].clone();
    app.region_page.total_entries = app.region_page.gen_totals[gt];
    if collected >= MAX_ROWS {
        let total: u64 = app.region_page.gen_totals.iter().sum();
        app.region_page.lines.push(format!(
            "showing first {} of {} populated records (across all generations)",
            MAX_ROWS, total
        ));
    }
    Ok(())
}

/// Load MMAP slot pool (MmapSlot, 64B each).
fn load_mmap_slots(app: &mut App, offset: u64, size: u64) -> Result<()> {
    let slot_size = std::mem::size_of::<MmapSlot>() as u64;
    let count = size / slot_size;
    app.region_page.total_entries = count;
    app.region_page.table_header =
        vec!["idx", "addr", "len", "pgoff", "pid", "exec", "filename_fp"];

    let window = (app.rows * 2) as u64;
    let end = window.min(count);

    let mut buf = vec![0u8; (end * slot_size) as usize];
    let read = unsafe {
        libc::pread(
            app.fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            offset as libc::off_t,
        )
    };
    let valid = (read.max(0) as u64 / slot_size).min(end) as usize;

    for i in 0..valid {
        let b = &buf[i * slot_size as usize..(i + 1) * slot_size as usize];
        let slot: MmapSlot = unsafe { std::ptr::read(b.as_ptr() as *const MmapSlot) };
        if slot.addr == 0 && slot.len == 0 && slot.pid == 0 {
            continue;
        }
        app.region_page.table_rows.push(vec![
            i.to_string(),
            format!("{:#x}", slot.addr),
            slot.len.to_string(),
            format!("{:#x}", slot.pgoff),
            slot.pid.to_string(),
            (slot.is_exec != 0).to_string(),
            format!("{:#x}", slot.filename_fp),
        ]);
    }
    if count > window {
        app.region_page
            .lines
            .push(format!("showing first {} of {} slots", window, count));
    }
    Ok(())
}

/// Show task-events region as hex-like overview (64B fixed slots).
fn load_task_events_region(app: &mut App, _offset: u64, size: u64) -> Result<()> {
    let slot_size = 64u64;
    let count = size / slot_size;
    app.region_page.total_entries = count;

    app.region_page.lines.push(format!(
        "task-events region: {} slots of {} bytes each (total {} bytes)",
        count, slot_size, size
    ));
    app.region_page.lines.push(
        "Format: FORK/EXIT/COMM/MMAP events — use convert(1) for human-readable output".into(),
    );
    Ok(())
}

// ============================================================================
// Universal navigation (works across Dict, ChunkIndex, and Region sections)
// ============================================================================

fn move_down(app: &mut App) -> Result<()> {
    match app.section().kind {
        SectionKind::Dict => {
            if app.cursor + 1 < app.dict.entries.len() {
                app.cursor += 1;
            } else {
                page_down(app)?;
            }
        }
        SectionKind::ChunkIndex(_) => {
            if app.chunk_page.cursor + 1 < app.chunk_page.entries.len() {
                app.chunk_page.cursor += 1;
            } else {
                page_down(app)?;
            }
        }
        SectionKind::Header | SectionKind::Region => {
            if app.region_page.scroll + app.rows < region_len(app) {
                app.region_page.scroll += 1;
            }
        }
        SectionKind::Ring(node) => scroll_ring(app, node, 1),
    }
    Ok(())
}

fn move_up(app: &mut App) -> Result<()> {
    match app.section().kind {
        SectionKind::Dict => {
            if app.cursor > 0 {
                app.cursor -= 1;
            } else {
                page_up(app)?;
            }
        }
        SectionKind::ChunkIndex(_) => {
            if app.chunk_page.cursor > 0 {
                app.chunk_page.cursor -= 1;
            } else {
                page_up(app)?;
            }
        }
        SectionKind::Header | SectionKind::Region => {
            if app.region_page.scroll > 0 {
                app.region_page.scroll -= 1;
            }
        }
        SectionKind::Ring(node) => scroll_ring(app, node, -1),
    }
    Ok(())
}

fn page_down(app: &mut App) -> Result<()> {
    match app.section().kind {
        SectionKind::Dict => page_down_dict(app),
        SectionKind::ChunkIndex(node) => page_down_chunk(app, node),
        SectionKind::Header | SectionKind::Region => page_down_region(app),
        SectionKind::Ring(node) => {
            scroll_ring(app, node, ring_visible_rows(app) as i64);
            Ok(())
        }
    }
}

fn page_up(app: &mut App) -> Result<()> {
    match app.section().kind {
        SectionKind::Dict => page_up_dict(app),
        SectionKind::ChunkIndex(node) => page_up_chunk(app, node),
        SectionKind::Header | SectionKind::Region => page_up_region(app),
        SectionKind::Ring(node) => {
            scroll_ring(app, node, -(ring_visible_rows(app) as i64));
            Ok(())
        }
    }
}

fn half_page_down(app: &mut App) -> Result<()> {
    let half = app.rows / 2;
    for _ in 0..half {
        move_down(app)?;
    }
    Ok(())
}

fn half_page_up(app: &mut App) -> Result<()> {
    let half = app.rows / 2;
    for _ in 0..half {
        move_up(app)?;
    }
    Ok(())
}

fn region_len(app: &App) -> usize {
    if app.region_page.table_rows.is_empty() {
        app.region_page.lines.len()
    } else {
        app.region_page.table_rows.len()
    }
}

fn ring_visible_rows(app: &App) -> u64 {
    app.rows.saturating_sub(5).max(1) as u64
}

fn ring_slots(app: &App) -> u64 {
    app.section().size / RING_SAMPLE_SLOT_SIZE as u64
}

fn ring_max_start(app: &App) -> u64 {
    ring_slots(app).saturating_sub(ring_visible_rows(app))
}

fn ring_start_for_chunk(app: &App, node: u32, chunk: u64) -> u64 {
    let slots = ring_slots(app);
    chunk_range(app, node)
        .map(|(_, count)| {
            let slots_per_chunk = (slots / count.max(1)).max(1);
            chunk
                .saturating_mul(slots_per_chunk)
                .min(ring_max_start(app))
        })
        .unwrap_or(0)
}

fn set_ring_start_slot(app: &mut App, node: u32, start_slot: u64) {
    let start_slot = start_slot.min(ring_max_start(app));
    app.ring.start_slot = start_slot;
    if let Some((_, count)) = chunk_range(app, node) {
        let slots = ring_slots(app);
        let slots_per_chunk = (slots / count.max(1)).max(1);
        app.ring.chunk = Some((start_slot / slots_per_chunk).min(count.saturating_sub(1)));
    } else {
        app.ring.chunk = None;
    }
}

fn set_ring_start_for_chunk(app: &mut App, node: u32, chunk: u64) {
    let start_slot = ring_start_for_chunk(app, node, chunk);
    set_ring_start_slot(app, node, start_slot);
}

fn scroll_ring(app: &mut App, node: u32, delta: i64) {
    let current = app.ring.start_slot as i64;
    let next = current.saturating_add(delta).max(0) as u64;
    set_ring_start_slot(app, node, next);
    let end = (app.ring.start_slot + ring_visible_rows(app)).min(ring_slots(app));
    app.status = format!(
        "ring slots {}..{} / {}",
        app.ring.start_slot,
        end.saturating_sub(1),
        ring_slots(app)
    );
}

// ---- Dict pagination ----

fn page_down_dict(app: &mut App) -> Result<()> {
    if app.dict.eof && app.dict.page + 1 >= app.dict.offsets.len() {
        return Ok(());
    }
    if app.dict.page + 1 < app.dict.offsets.len() {
        app.dict.page += 1;
        app.cursor = 0;
        load_dict_page(app)?;
    }
    Ok(())
}

fn page_up_dict(app: &mut App) -> Result<()> {
    if app.dict.page > 0 {
        app.dict.page -= 1;
        app.cursor = 0;
        load_dict_page(app)?;
    }
    Ok(())
}

// ---- Chunk-index pagination ----

fn page_down_chunk(app: &mut App, node: u32) -> Result<()> {
    let Some(range) = chunk_range(app, node) else {
        return Ok(());
    };
    let total_chunks = range.1;
    if app.chunk_page.start_idx + app.chunk_page.page_size as u64 >= total_chunks {
        return Ok(()); // already at end
    }
    app.chunk_page.start_idx += app.chunk_page.page_size as u64;
    app.chunk_page.cursor = 0;
    refresh_chunk_page(app, node)?;
    Ok(())
}

fn page_up_chunk(app: &mut App, node: u32) -> Result<()> {
    if chunk_range(app, node).is_none() {
        return Ok(());
    }
    if app.chunk_page.start_idx == 0 {
        return Ok(());
    }
    app.chunk_page.start_idx = app
        .chunk_page
        .start_idx
        .saturating_sub(app.chunk_page.page_size as u64);
    app.chunk_page.cursor = 0;
    refresh_chunk_page(app, node)?;
    Ok(())
}

/// Reload the chunk page entries for the current start_idx.
fn refresh_chunk_page(app: &mut App, node: u32) -> Result<()> {
    let Some(range) = chunk_range(app, node) else {
        app.chunk_page.entries.clear();
        return Ok(());
    };
    let total = range.1;
    app.chunk_page.entries.clear();
    app.chunk_page.page_size = app.rows.saturating_sub(7).max(1);
    let end = (app.chunk_page.start_idx + app.chunk_page.page_size as u64).min(total);
    for idx in app.chunk_page.start_idx..end {
        if let Some(hit) = read_chunk_hit(app.fd, range.0, idx)? {
            app.chunk_page.entries.push(hit);
        } else {
            // slot is zero (free) — show empty entry
            app.chunk_page.entries.push(ChunkHit {
                idx,
                first: 0,
                last: 0,
            });
        }
    }
    app.status = format!(
        "chunk {}..{} / {} ({}%)",
        app.chunk_page.start_idx,
        end.saturating_sub(1),
        total,
        end * 100 / total.max(1)
    );
    Ok(())
}

// ---- Region pagination ----

fn page_down_region(app: &mut App) -> Result<()> {
    let len = region_len(app);
    let page = app.rows;
    if app.region_page.scroll + page >= len {
        return Ok(());
    }
    app.region_page.scroll = (app.region_page.scroll + page).min(len.saturating_sub(page));
    Ok(())
}

fn page_up_region(app: &mut App) -> Result<()> {
    app.region_page.scroll = app.region_page.scroll.saturating_sub(app.rows);
    Ok(())
}

fn start_time_input(app: &mut App) {
    if matches!(app.section().kind, SectionKind::Ring(_)) {
        app.input_mode = InputMode::Time;
        app.input.clear();
        app.status = String::from("enter time: YYYY-MM-DD HH:MM:SS");
    } else {
        app.status = String::from("time jump is only available in ringbuffer sections");
    }
}

fn toggle_dict_ips(app: &mut App) {
    if !matches!(app.section().kind, SectionKind::Dict) {
        return;
    }
    let Some(DictEntry::Callchain { offset, ips, .. }) = app.dict.entries.get(app.cursor) else {
        app.status = String::from("selected dict entry has no ips array");
        return;
    };
    if app.dict.expanded_offsets.remove(offset) {
        app.status = format!("collapsed ips @offset {:#x}", *offset);
    } else {
        app.dict.expanded_offsets.insert(*offset);
        app.status = format!("expanded {} ips @offset {:#x}", ips.len(), *offset);
    }
}

fn jump_time(app: &mut App, input: &str) -> Result<()> {
    let SectionKind::Ring(node) = app.section().kind else {
        app.status = String::from("time jump is only available in ringbuffer sections");
        return Ok(());
    };
    let target = match parse_time_spec(input) {
        Ok(v) => v,
        Err(e) => {
            app.status = format!("invalid time: {}", e);
            return Ok(());
        }
    };
    match nearest_chunk(app, node, target)? {
        Some((idx, first, last)) => {
            set_ring_start_for_chunk(app, node, idx);
            app.ring.message = format!("selected chunk {}: {}..{} ns", idx, first, last);
            app.status = String::from("jumped using chunk availability index");
        }
        None => app.status = String::from("no indexed samples found"),
    }
    Ok(())
}

fn jump_tail(app: &mut App) -> Result<()> {
    match app.section().kind {
        SectionKind::Ring(node) => match last_chunk(app, node)? {
            Some((idx, first, last)) => {
                set_ring_start_for_chunk(app, node, idx);
                app.ring.message = format!("tail chunk {}: {}..{} ns", idx, first, last);
                app.status = String::from("jumped to ringbuffer tail");
            }
            None => app.status = String::from("no indexed samples found"),
        },
        SectionKind::Dict => {
            while !app.dict.eof {
                let before = app.dict.page;
                page_down_dict(app)?;
                if app.dict.page == before {
                    break;
                }
            }
            app.cursor = app.dict.entries.len().saturating_sub(1);
            app.status = String::from("jumped to dict tail");
        }
        SectionKind::ChunkIndex(node) => match last_chunk(app, node)? {
            Some((idx, first, last)) => {
                let page_size = app.rows.saturating_sub(7).max(1) as u64;
                app.chunk_page.start_idx = (idx / page_size) * page_size;
                app.chunk_page.cursor = 0;
                refresh_chunk_page(app, node)?;
                app.chunk_page.cursor = app
                    .chunk_page
                    .entries
                    .iter()
                    .position(|hit| hit.idx == idx)
                    .unwrap_or(0);
                app.status = format!("jumped to tail chunk {}: {}..{} ns", idx, first, last);
            }
            None => app.status = String::from("no indexed samples found"),
        },
        SectionKind::Header | SectionKind::Region => {
            let len = region_len(app);
            if len > 0 {
                app.region_page.scroll = len.saturating_sub(app.rows);
                app.status = String::from("jumped to region tail");
            } else {
                app.status = String::from("region is empty");
            }
        }
    }
    Ok(())
}

fn nearest_chunk(app: &App, node: u32, target: u64) -> Result<Option<(u64, u64, u64)>> {
    let Some((base, count)) = chunk_range(app, node) else {
        return Ok(None);
    };
    let Some(sampled) = bounded_nearest_chunk(app.fd, base, count, target)? else {
        return Ok(None);
    };
    let refined = refine_nearest_chunk(app.fd, base, count, target, sampled.idx)?;
    Ok(Some(refined.unwrap_or(sampled).into_tuple()))
}

fn bounded_nearest_chunk(fd: i32, base: u64, count: u64, target: u64) -> Result<Option<ChunkHit>> {
    if count == 0 {
        return Ok(None);
    }
    let stride = count.div_ceil(MAX_CHUNK_INDEX_PROBES).max(1);
    let mut best = None;
    let mut idx = 0;
    while idx < count {
        update_best_chunk(fd, base, idx, target, &mut best)?;
        idx = idx.saturating_add(stride);
    }
    if count > 1 {
        update_best_chunk(fd, base, count - 1, target, &mut best)?;
    }
    Ok(best.map(|(hit, _)| hit))
}

fn refine_nearest_chunk(
    fd: i32,
    base: u64,
    count: u64,
    target: u64,
    center: u64,
) -> Result<Option<ChunkHit>> {
    let half = (LOCAL_CHUNK_REFINE_PROBES / 2).min(center);
    let start = center - half;
    let end = (start + LOCAL_CHUNK_REFINE_PROBES).min(count);
    let mut best = None;
    for idx in start..end {
        update_best_chunk(fd, base, idx, target, &mut best)?;
    }
    Ok(best.map(|(hit, _)| hit))
}

fn update_best_chunk(
    fd: i32,
    base: u64,
    idx: u64,
    target: u64,
    best: &mut Option<(ChunkHit, u64)>,
) -> Result<()> {
    let Some(hit) = read_chunk_hit(fd, base, idx)? else {
        return Ok(());
    };
    let distance = hit.distance_to(target);
    if best.as_ref().is_none_or(|(_, current)| distance < *current) {
        *best = Some((hit, distance));
    }
    Ok(())
}

fn first_chunk(app: &App, node: u32) -> Result<Option<(u64, u64, u64)>> {
    let Some((base, count)) = chunk_range(app, node) else {
        return Ok(None);
    };
    if count == 0 {
        return Ok(None);
    }
    let end = HEAD_CHUNK_PROBES.min(count);
    for idx in 0..end {
        if let Some(hit) = read_chunk_hit(app.fd, base, idx)? {
            return Ok(Some(hit.into_tuple()));
        }
    }
    Ok(bounded_nearest_chunk(app.fd, base, count, 0)?.map(ChunkHit::into_tuple))
}

fn last_chunk(app: &App, node: u32) -> Result<Option<(u64, u64, u64)>> {
    let Some((base, count)) = chunk_range(app, node) else {
        return Ok(None);
    };
    if count == 0 {
        return Ok(None);
    }

    if let Some(idx) = estimated_tail_chunk(app, node, count)
        && let Some(hit) = probe_tail_window(app.fd, base, count, idx)?
    {
        return Ok(Some(hit.into_tuple()));
    }

    if let Some(hit) = probe_tail_window(app.fd, base, count, count - 1)? {
        return Ok(Some(hit.into_tuple()));
    }

    Ok(bounded_nearest_chunk(app.fd, base, count, u64::MAX)?.map(ChunkHit::into_tuple))
}

fn estimated_tail_chunk(app: &App, node: u32, count: u64) -> Option<u64> {
    let section = app
        .sections
        .iter()
        .find(|s| s.kind == SectionKind::Ring(node))?;
    let slots = section.size / RING_SAMPLE_SLOT_SIZE as u64;
    if slots == 0 {
        return None;
    }
    let head = *app.header.ring_head.get(node as usize)? % slots;
    let samples = *app
        .header
        .stats_samples_per_numa
        .get(node as usize)
        .unwrap_or(&0);
    if samples == 0 && head == 0 {
        return None;
    }
    let tail_slot = (head + slots - 1) % slots;
    let slots_per_chunk = (slots / count).max(1);
    Some((tail_slot / slots_per_chunk).min(count - 1))
}

fn probe_tail_window(fd: i32, base: u64, count: u64, center: u64) -> Result<Option<ChunkHit>> {
    let mut remaining = TAIL_CHUNK_PROBES.min(count);
    let mut idx = center.min(count - 1);
    loop {
        if let Some(hit) = read_chunk_hit(fd, base, idx)? {
            return Ok(Some(hit));
        }
        if remaining == 1 || idx == 0 {
            break;
        }
        remaining -= 1;
        idx -= 1;
    }
    Ok(None)
}

fn chunk_range(app: &App, node: u32) -> Option<(u64, u64)> {
    app.sections.iter().find_map(|s| match s.kind {
        SectionKind::ChunkIndex(n) if n == node => Some((s.offset, s.size / 16)),
        _ => None,
    })
}

fn read_chunk_hit(fd: i32, base: u64, idx: u64) -> Result<Option<ChunkHit>> {
    Ok(read_chunk(fd, base + idx * 16)?.map(|(first, last)| ChunkHit { idx, first, last }))
}

fn read_chunk(fd: i32, offset: u64) -> Result<Option<(u64, u64)>> {
    let mut buf = [0u8; 16];
    let n = unsafe {
        libc::pread(
            fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            offset as libc::off_t,
        )
    };
    if n != buf.len() as isize {
        return Ok(None);
    }
    let first = u64::from_ne_bytes(buf[0..8].try_into().unwrap());
    let last = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
    Ok((first != 0 && last != 0).then_some((first, last)))
}

fn read_ring_slot(fd: i32, offset: u64, version: u32) -> Result<Option<RingSampleSlot>> {
    let mut buf = [0u8; RING_SAMPLE_SLOT_SIZE];
    let n = unsafe {
        libc::pread(
            fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            offset as libc::off_t,
        )
    };
    if n != buf.len() as isize {
        return Ok(None);
    }
    let mut slot = RingSampleSlot::from_bytes(&buf);
    if version == 19 {
        slot._reserved = 0;
    }
    Ok((slot.time != 0 && slot.is_cpu_sample()).then_some(slot))
}

fn render(frame: &mut Frame, app: &App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Length(4),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(frame.area());
    render_header(frame, chunks[0], app);
    render_tabs(frame, chunks[1], app);
    render_body(frame, chunks[2], app);
    render_status(frame, chunks[3], app);
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let total: u64 = app.header.stats_samples_per_numa.iter().sum();
    let lines = vec![
        Line::from(Span::styled(
            " PMU File Viewer",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(format!(" File: {}", app.path)),
        Line::from(format!(
            " Version: {}  Created: {} ns  Nodes: {}",
            app.header.version, app.header.creation_timestamp_ns, app.header.num_numa_nodes
        )),
        Line::from(format!(
            " Ring stride: {} MB  Chunk: {} KB  Samples: {}",
            app.header.ring_buffer_stride / 1024 / 1024,
            app.header.chunk_size_kb,
            total
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::BOTTOM)),
        area,
    );
}

fn render_tabs(frame: &mut Frame, area: Rect, app: &App) {
    let mut text = String::new();
    for (idx, section) in app.sections.iter().enumerate() {
        let tab = if idx == app.selected {
            format!("[{}] ", section.name)
        } else {
            format!(" {}  ", section.name)
        };
        text.push_str(&tab);
    }
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(Color::Yellow))
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::BOTTOM)),
        area,
    );
}

fn render_body(frame: &mut Frame, area: Rect, app: &App) {
    if let Some(error) = &app.section_state.error {
        render_section_error(frame, area, app, error);
        return;
    }
    match app.section().kind {
        SectionKind::Header => render_region(frame, area, app),
        SectionKind::Dict => render_dict(frame, area, app),
        SectionKind::Ring(node) => render_ring(frame, area, app, node),
        SectionKind::ChunkIndex(node) => render_chunk(frame, area, app, node),
        SectionKind::Region => render_region(frame, area, app),
    }
}

fn render_section_error(frame: &mut Frame, area: Rect, app: &App, error: &str) {
    let section = app.section();
    let lines = vec![
        Line::from(format!("section={}", section.name)),
        Line::from(format!(
            "offset={:#x} size={} bytes",
            section.offset, section.size
        )),
        Line::from(format!("error={}", error)),
        Line::from("switch to another section to continue browsing"),
    ];
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title("section error"),
        ),
        area,
    );
}

fn render_dict(frame: &mut Frame, area: Rect, app: &App) {
    if app.dict.entries.is_empty() {
        frame.render_widget(
            Paragraph::new("No entries").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(app.section().name.as_str()),
            ),
            area,
        );
        return;
    }
    // The `nr` column carries a callchain's frame count, which only exists for
    // callchain entries. The metadata-filename region holds only filenames, so
    // its `nr` column is always empty — drop it there.
    let show_nr = app.section().name == "callchain-dict";

    let mut rows = Vec::new();
    for (idx, entry) in app.dict.entries.iter().enumerate() {
        let style = if idx == app.cursor {
            Style::default().fg(Color::White).bg(Color::DarkGray)
        } else {
            Style::default()
        };
        rows.push(dict_row(app.dict.global_start + idx as u64, entry, show_nr).style(style));
        if let DictEntry::Callchain { offset, ips, .. } = entry
            && app.dict.expanded_offsets.contains(offset)
        {
            rows.extend(ips.iter().enumerate().map(|(ip_idx, ip)| {
                if show_nr {
                    Row::new(vec![
                        Cell::from(""),
                        Cell::from(""),
                        Cell::from(""),
                        Cell::from(""),
                        Cell::from(format!("[{}]", ip_idx)),
                        Cell::from(format!("{:#x}", ip)),
                    ])
                    .style(Style::default().fg(Color::Cyan))
                } else {
                    Row::new(vec![
                        Cell::from(""),
                        Cell::from(""),
                        Cell::from(""),
                        Cell::from(""),
                        Cell::from(format!("[{}] {:#x}", ip_idx, ip)),
                    ])
                    .style(Style::default().fg(Color::Cyan))
                }
            }));
        }
    }
    let widths: Vec<Constraint> = if show_nr {
        vec![
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(18),
            Constraint::Length(6),
            Constraint::Min(20),
        ]
    } else {
        vec![
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Length(18),
            Constraint::Min(20),
        ]
    };
    let header = if show_nr {
        table_header(&["idx", "type", "offset", "fingerprint", "nr", "detail"])
    } else {
        table_header(&["idx", "type", "offset", "fingerprint", "detail"])
    };
    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!("{}  (Enter: expand callchain)", app.section().name)),
    );
    frame.render_widget(table, area);
}

fn dict_row(global_idx: u64, entry: &DictEntry, show_nr: bool) -> Row<'static> {
    match entry {
        DictEntry::Callchain {
            offset,
            fingerprint,
            nr,
            ips,
        } => {
            let mut cells = vec![
                Cell::from(global_idx.to_string()),
                Cell::from("CHAIN"),
                Cell::from(format!("{:#x}", offset)),
                Cell::from(format!("{:#x}", fingerprint)),
            ];
            if show_nr {
                cells.push(Cell::from(nr.to_string()));
            }
            cells.push(Cell::from(format!(
                "first_ip={:#x}",
                ips.first().copied().unwrap_or(0)
            )));
            Row::new(cells)
        }
        DictEntry::Filename {
            offset,
            fingerprint,
            name,
        } => {
            let mut cells = vec![
                Cell::from(global_idx.to_string()),
                Cell::from("FNAME"),
                Cell::from(format!("{:#x}", offset)),
                Cell::from(format!("{:#x}", fingerprint)),
            ];
            if show_nr {
                cells.push(Cell::from(""));
            }
            cells.push(Cell::from(name.clone()));
            Row::new(cells)
        }
        DictEntry::Unknown { offset, magic } => {
            let mut cells = vec![
                Cell::from(global_idx.to_string()),
                Cell::from("UNKNOWN"),
                Cell::from(format!("{:#x}", offset)),
                Cell::from(format!("{:#x}", magic)),
            ];
            if show_nr {
                cells.push(Cell::from(""));
            }
            cells.push(Cell::from(""));
            Row::new(cells)
        }
    }
}

fn table_header(columns: &[&'static str]) -> Row<'static> {
    Row::new(
        columns
            .iter()
            .map(|&name| Cell::from(name))
            .collect::<Vec<_>>(),
    )
    .style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )
}

fn format_callchain_len(len: u16) -> String {
    if len as usize >= MAX_CALLCHAIN_DEPTH {
        format!(">={}", MAX_CALLCHAIN_DEPTH)
    } else {
        len.to_string()
    }
}

fn ring_row(slot_idx: u64, slot: &RingSampleSlot) -> Row<'static> {
    Row::new(vec![
        Cell::from(slot_idx.to_string()),
        Cell::from(format_ktime(slot.time)),
        Cell::from(slot.pid.to_string()),
        Cell::from(slot.tid.to_string()),
        Cell::from(slot.cpu.to_string()),
        Cell::from(format_callchain_len(slot.callchain_len)),
        Cell::from(format!("{:#x}", slot.fingerprint)),
    ])
}

fn render_ring(frame: &mut Frame, area: Rect, app: &App, node: u32) {
    let head = app
        .header
        .ring_head
        .get(node as usize)
        .copied()
        .unwrap_or(0);
    let samples = app
        .header
        .stats_samples_per_numa
        .get(node as usize)
        .copied()
        .unwrap_or(0);
    let section = app.section();
    let slots = section.size / RING_SAMPLE_SLOT_SIZE as u64;
    let selected = app
        .ring
        .chunk
        .map_or_else(|| "none".to_string(), |c| c.to_string());
    let start_slot = app.ring.start_slot.min(slots.saturating_sub(1));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(7), Constraint::Min(1)])
        .split(area);

    let info = vec![
        Line::from(format!(
            "node={} offset={:#x} size={} bytes",
            node, section.offset, section.size
        )),
        Line::from(format!("slots={} head={} samples={}", slots, head, samples)),
        Line::from(format!(
            "selected_chunk={} start_slot={}",
            selected, start_slot
        )),
        Line::from(app.ring.message.as_str()),
        Line::from("g: jump to time"),
    ];
    frame.render_widget(
        Paragraph::new(info).block(Block::default().borders(Borders::ALL).title("ringbuffer")),
        chunks[0],
    );

    let mut rows = Vec::new();
    for slot_idx in start_slot..slots.min(start_slot.saturating_add(ring_visible_rows(app))) {
        let offset = section.offset + slot_idx * RING_SAMPLE_SLOT_SIZE as u64;
        match read_ring_slot(app.fd, offset, app.header.version) {
            Ok(Some(slot)) => rows.push(ring_row(slot_idx, &slot)),
            Ok(None) => {}
            Err(e) => {
                rows.push(Row::new(vec![Cell::from(format!(
                    "read error at slot {}: {}",
                    slot_idx, e
                ))]));
                break;
            }
        }
    }
    if rows.is_empty() {
        rows.push(Row::new(vec![Cell::from(
            "No samples visible from this position",
        )]));
    }

    let widths = [
        Constraint::Length(10),
        Constraint::Length(19),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(4),
        Constraint::Length(13),
        Constraint::Min(12),
    ];
    let table = Table::new(rows, widths)
        .header(table_header(&[
            "idx",
            "local_time",
            "pid",
            "tid",
            "cpu",
            "callchain_len",
            "fingerprint",
        ]))
        .block(Block::default().borders(Borders::ALL).title("samples"));
    frame.render_widget(table, chunks[1]);
}

fn render_chunk(frame: &mut Frame, area: Rect, app: &App, _node: u32) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(1)])
        .split(area);

    let info = vec![Line::from(format!(
        "offset={:#x} size={} bytes | entries={} | page={}..{}",
        app.section().offset,
        app.section().size,
        app.section().size / 16,
        app.chunk_page.start_idx,
        app.chunk_page.start_idx + app.chunk_page.entries.len() as u64,
    ))];
    frame.render_widget(
        Paragraph::new(info).block(Block::default().borders(Borders::ALL).title("chunk index")),
        chunks[0],
    );

    let rows = app
        .chunk_page
        .entries
        .iter()
        .enumerate()
        .map(|(idx, hit)| {
            let style = if idx == app.chunk_page.cursor {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let row = if hit.first == 0 && hit.last == 0 {
                Row::new(vec![
                    Cell::from(hit.idx.to_string()),
                    Cell::from("[free]"),
                    Cell::from(""),
                ])
            } else {
                Row::new(vec![
                    Cell::from(hit.idx.to_string()),
                    Cell::from(format_ktime(hit.first)),
                    Cell::from(format_ktime(hit.last)),
                ])
            };
            row.style(style)
        })
        .collect::<Vec<_>>();

    let widths = [
        Constraint::Length(8),
        Constraint::Length(19),
        Constraint::Length(19),
    ];
    let table = Table::new(rows, widths)
        .header(table_header(&["chunk", "first_local", "last_local"]))
        .block(Block::default().borders(Borders::ALL).title("chunks"));
    frame.render_widget(table, chunks[1]);
}

fn render_region(frame: &mut Frame, area: Rect, app: &App) {
    if !app.region_page.table_header.is_empty() {
        render_region_table(frame, area, app);
        return;
    }

    let section = app.section();
    let scroll = app.region_page.scroll;
    let visible_end = (scroll + area.height as usize).min(app.region_page.lines.len());
    let visible = &app.region_page.lines[scroll..visible_end];

    let mut items: Vec<ListItem> = Vec::new();

    items.push(ListItem::new(Line::from(format!(
        "section={}  offset={:#x}  size={} bytes  entries={}",
        section.name, section.offset, section.size, app.region_page.total_entries,
    ))));
    items.push(ListItem::new(Line::from("───")));

    let total = app.region_page.lines.len();
    let shown = visible.len();
    let pct = if total > 0 {
        (scroll + shown) * 100 / total
    } else {
        0
    };
    items.push(ListItem::new(Line::from(format!(
        "entries={}..{} / {}  ({}%)",
        scroll,
        scroll + shown,
        total,
        pct,
    ))));

    for line in visible {
        items.push(ListItem::new(Line::from(line.as_str())));
    }

    frame.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(section.name.clone()),
        ),
        area,
    );
}

fn render_region_table(frame: &mut Frame, area: Rect, app: &App) {
    let section = app.section();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Min(1)])
        .split(area);

    // For the task-records section, show one tab per generation slice (records
    // are `pid * generation_depth + generation`); the active generation is
    // bracketed. `[` / `]` step between generations.
    let title = if section.name == "task-records" && app.header.task_pid_generation_depth > 1 {
        let depth = app.header.task_pid_generation_depth as usize;
        let mut s = String::from("task-records  ");
        for g in 0..depth {
            if g == app.gen_tab {
                s.push_str(&format!("[gen{}] ", g));
            } else {
                s.push_str(&format!("gen{} ", g));
            }
        }
        s.push_str("  ([ ] switch gen)");
        s
    } else {
        section.name.clone()
    };

    let total = app.region_page.table_rows.len();
    let scroll = app.region_page.scroll.min(total.saturating_sub(1));
    let table_height = chunks[1].height.saturating_sub(3).max(1) as usize;
    let visible_end = (scroll + table_height).min(total);
    let pct = if total > 0 {
        visible_end * 100 / total
    } else {
        0
    };

    let mut info = vec![
        Line::from(format!(
            "section={}  offset={:#x}  size={} bytes  entries={}",
            section.name, section.offset, section.size, app.region_page.total_entries,
        )),
        Line::from(format!(
            "rows={}..{} / {} ({}%)",
            scroll, visible_end, total, pct
        )),
    ];
    info.extend(
        app.region_page
            .lines
            .iter()
            .map(|line| Line::from(line.as_str())),
    );
    frame.render_widget(
        Paragraph::new(info).block(Block::default().borders(Borders::ALL).title(title)),
        chunks[0],
    );

    let rows = app.region_page.table_rows[scroll..visible_end]
        .iter()
        .map(|cells| Row::new(cells.iter().cloned().map(Cell::from).collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    let widths = match app.region_page.table_header.as_slice() {
        ["idx", "addr", "len", "pgoff", "pid", "exec", "filename_fp"] => vec![
            Constraint::Length(8),
            Constraint::Length(18),
            Constraint::Length(12),
            Constraint::Length(12),
            Constraint::Length(8),
            Constraint::Length(6),
            Constraint::Min(18),
        ],
        [
            "id",
            "tgid",
            "ppid",
            "status",
            "exec",
            "kind",
            "fork time",
            "exit time",
            "ord",
            "comm",
        ] => {
            vec![
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(7),
                Constraint::Length(5),
                Constraint::Length(7),
                Constraint::Length(19),
                Constraint::Length(19),
                Constraint::Length(8),
                Constraint::Min(16),
            ]
        }
        _ => app
            .region_page
            .table_header
            .iter()
            .map(|_| Constraint::Min(8))
            .collect(),
    };
    let table = Table::new(rows, widths)
        .header(table_header(&app.region_page.table_header))
        .block(Block::default().borders(Borders::ALL).title("rows"));
    frame.render_widget(table, chunks[1]);
}

fn render_status(frame: &mut Frame, area: Rect, app: &App) {
    let text = match app.input_mode {
        InputMode::None => app.status.clone(),
        InputMode::Time => format!("time> {}", app.input),
    };
    let lines = vec![
        Line::from(Span::styled(
            text,
            Style::default().fg(Color::Black).bg(Color::White),
        )),
        Line::from(Span::styled(
            HELP_TEXT,
            Style::default().fg(Color::Black).bg(Color::White),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

impl App {
    fn section(&self) -> &Section {
        &self.sections[self.selected]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::AsRawFd;

    fn test_layout() -> FileLayout {
        FileLayout {
            total_size: 0,
            header_offset: 0,
            header_size: 1024,
            chunk_index_offset: 4096,
            chunk_index_stride: 4096,
            task_event_offset: 0,
            task_event_size: 0,
            ring_buffers_offset: 12288,
            ring_buffer_stride: RING_SAMPLE_SLOT_SIZE as u64 * 16,
            slots_per_ring: 16,
            num_numa_nodes: 2,
            task_index_ht_offset: 0,
            task_index_ht_size: 0,
            task_index_records_offset: 0,
            task_index_records_size: 0,
            task_index_mmap_offset: 0,
            task_index_mmap_size: 0,
            task_index_pid_ht_capacity: 0,
            task_index_max_records: 0,
            task_index_generation_depth: 1,
            task_index_max_mmap: 0,
            callchain_dict_region_offset: 16384,
            callchain_dict_region_size: 4096,
            metadata_filename_region_offset: 24576,
            metadata_filename_region_size: 4096,
        }
    }

    fn write_chunk(file: &mut std::fs::File, idx: u64, first: u64, last: u64) {
        file.seek(SeekFrom::Start(idx * 16)).unwrap();
        file.write_all(&first.to_ne_bytes()).unwrap();
        file.write_all(&last.to_ne_bytes()).unwrap();
    }

    #[test]
    fn builds_section_index_from_layout_metadata() {
        let sections = build_sections(&test_layout());
        let names: Vec<_> = sections.iter().map(|s| s.name.as_str()).collect();

        assert_eq!(names[0], "header");
        assert!(names.contains(&"chunk:n0"));
        assert!(names.contains(&"ring:n0"));
        assert!(names.contains(&"chunk:n1"));
        assert!(names.contains(&"ring:n1"));
        assert!(names.contains(&"callchain-dict"));
        assert!(names.contains(&"metadata-filename"));
        assert!(!names.contains(&"task-events"));
    }

    #[test]
    fn bounded_time_jump_uses_sparse_chunk_index() {
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(8 * 16).unwrap();
        write_chunk(&mut file, 1, 100, 199);
        write_chunk(&mut file, 4, 400, 499);
        write_chunk(&mut file, 7, 700, 799);

        let hit = bounded_nearest_chunk(file.as_raw_fd(), 0, 8, 450)
            .unwrap()
            .unwrap();
        assert_eq!(hit.idx, 4);
        assert_eq!((hit.first, hit.last), (400, 499));

        let refined = refine_nearest_chunk(file.as_raw_fd(), 0, 8, 720, hit.idx)
            .unwrap()
            .unwrap();
        assert_eq!(refined.idx, 7);
    }

    fn test_app_for_ring(rows: usize) -> App {
        let sections = build_sections(&test_layout());
        let selected = sections
            .iter()
            .position(|s| s.kind == SectionKind::Ring(0))
            .unwrap();
        App {
            path: String::from("test.pmu"),
            fd: -1,
            header: PmuFileHeader::default(),
            sections,
            selected,
            rows,
            gen_tab: 0,
            cursor: 0,
            dict: DictPage::default(),
            ring: RingFocus::default(),
            chunk_page: ChunkPage::default(),
            region_page: RegionPage::default(),
            section_state: SectionState::default(),
            input_mode: InputMode::None,
            input: String::new(),
            status: String::new(),
        }
    }

    #[test]
    fn header_page_uses_debug_output_for_all_fields() {
        let mut app = test_app_for_ring(10);
        app.selected = app
            .sections
            .iter()
            .position(|s| s.kind == SectionKind::Header)
            .unwrap();

        load_header_page(&mut app);
        let text = app.region_page.lines.join("\n");
        assert!(text.contains("PmuFileHeader"));
        assert!(text.contains("magic"));
        assert!(text.contains("ring_head"));
        assert!(text.contains("stats_metadata_filename_active_count"));
        assert!(app.region_page.total_entries as usize >= app.region_page.lines.len());
    }

    #[test]
    fn ring_page_navigation_updates_start_slot() {
        let mut app = test_app_for_ring(10);
        assert_eq!(ring_visible_rows(&app), 5);

        page_down(&mut app).unwrap();
        assert_eq!(app.ring.start_slot, 5);
        page_down(&mut app).unwrap();
        assert_eq!(app.ring.start_slot, 10);
        page_down(&mut app).unwrap();
        assert_eq!(app.ring.start_slot, 11);

        page_up(&mut app).unwrap();
        assert_eq!(app.ring.start_slot, 6);
        move_up(&mut app).unwrap();
        assert_eq!(app.ring.start_slot, 5);
    }

    #[test]
    fn callchain_len_at_cap_is_rendered_as_truncated() {
        assert_eq!(format_callchain_len(0), "0");
        assert_eq!(format_callchain_len(7), "7");
        assert_eq!(
            format_callchain_len(MAX_CALLCHAIN_DEPTH as u16),
            format!(">={}", MAX_CALLCHAIN_DEPTH)
        );
    }

    fn write_chunk_at(file: &mut std::fs::File, base: u64, idx: u64, first: u64, last: u64) {
        file.seek(SeekFrom::Start(base + idx * 16)).unwrap();
        file.write_all(&first.to_ne_bytes()).unwrap();
        file.write_all(&last.to_ne_bytes()).unwrap();
    }

    #[test]
    fn jump_tail_in_chunk_index_section_locates_tail_chunk() {
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(4096 + 32 * 16).unwrap();
        // chunk:n0 region starts at offset 4096 (test_layout).
        write_chunk_at(&mut file, 4096, 3, 300, 399);
        write_chunk_at(&mut file, 4096, 10, 1000, 1099);

        let mut app = test_app_for_ring(10);
        app.fd = file.as_raw_fd();
        // ring: 16 slots (test_layout ring_buffer_stride / RING_SAMPLE_SLOT_SIZE),
        // 256 chunks per node. ring_head=11 → tail_slot=10 → estimated chunk 10.
        app.header.ring_head[0] = 11;
        app.header.stats_samples_per_numa[0] = 5000;
        app.selected = app
            .sections
            .iter()
            .position(|s| s.kind == SectionKind::ChunkIndex(0))
            .unwrap();

        jump_tail(&mut app).unwrap();
        assert!(
            !app.status.contains("only has metadata view"),
            "unexpected status: {}",
            app.status
        );
        assert!(
            app.status.contains("tail chunk 10"),
            "status: {}",
            app.status
        );
        assert!(
            app.chunk_page.entries.iter().any(|hit| hit.idx == 10),
            "chunk page should contain tail chunk 10"
        );
    }

    #[test]
    fn jump_tail_in_region_section_scrolls_to_end() {
        let mut app = test_app_for_ring(10);
        app.sections.push(Section {
            name: String::from("task-records"),
            offset: 0,
            size: 4096,
            kind: SectionKind::Region,
        });
        app.selected = app.sections.len() - 1;
        app.region_page.lines = (0..50).map(|i| format!("record {}", i)).collect();
        app.region_page.table_rows.clear();

        jump_tail(&mut app).unwrap();
        assert_eq!(app.status, "jumped to region tail");
        assert_eq!(app.region_page.scroll, 50 - 10);
    }

    #[test]
    fn jump_tail_in_header_section_does_not_error() {
        let mut app = test_app_for_ring(10);
        app.selected = app
            .sections
            .iter()
            .position(|s| s.kind == SectionKind::Header)
            .unwrap();
        load_header_page(&mut app);

        jump_tail(&mut app).unwrap();
        assert!(
            app.status.contains("jumped to region tail"),
            "status: {}",
            app.status
        );
    }

    #[test]
    fn tail_probe_is_bounded_and_returns_nearest_previous_chunk() {
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(8 * 16).unwrap();
        write_chunk(&mut file, 2, 200, 299);
        write_chunk(&mut file, 5, 500, 599);

        let hit = probe_tail_window(file.as_raw_fd(), 0, 8, 7)
            .unwrap()
            .unwrap();
        assert_eq!(hit.idx, 5);

        let empty = tempfile::tempfile().unwrap();
        empty.set_len(8 * 16).unwrap();
        assert!(
            probe_tail_window(empty.as_raw_fd(), 0, 8, 7)
                .unwrap()
                .is_none()
        );
    }
}
