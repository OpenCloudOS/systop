use std::collections::{BTreeMap, HashMap};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use blazesym::MaybeDefault;
use blazesym::symbolize::source::{Elf, Kernel, Source};
use blazesym::symbolize::{Input, Symbolized};
use serde::Serialize;

use super::core::pmu_file::{EmbeddedDictReader, PmuFileReader};
use super::metadata::{bound_task_lifetimes, read_mmap_slots_fifo};
use super::task_event_index::{MmapSlot, TaskRecord, same_snapshot_identity};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Frame {
    pub ip: String,
    pub query: String,
    pub context: String,
    pub name: Option<String>,
    pub address: Option<String>,
    pub offset: Option<String>,
    pub module: Option<String>,
    pub reason: Option<String>,
}

impl Frame {
    pub(crate) fn unknown(context: &str, ip: u64, reason: &str) -> Self {
        Self {
            ip: format!("0x{ip:x}"),
            query: format!("0x{ip:x}"),
            context: context.into(),
            name: None,
            address: None,
            offset: None,
            module: None,
            reason: Some(reason.into()),
        }
    }

    pub(crate) fn label(&self) -> String {
        match &self.name {
            Some(name) => format!(
                "[{}] {}{}",
                self.context,
                name,
                self.module
                    .as_ref()
                    .map(|module| format!(" ({module})"))
                    .unwrap_or_default()
            ),
            None => format!("[{}] {}", self.context, self.ip),
        }
    }

    pub(crate) fn key(&self) -> String {
        match &self.name {
            Some(_) => format!(
                "{}:{}:{}",
                self.context,
                self.module.as_deref().unwrap_or(""),
                self.address.as_deref().unwrap_or("")
            ),
            None => format!("{}:{}", self.context, self.ip),
        }
    }

    pub(crate) fn detail(&self) -> String {
        let label = self.label();
        match &self.offset {
            Some(offset) => format!("{label}+{offset} · {}", self.ip),
            None => format!(
                "{label} · {}",
                self.reason.as_deref().unwrap_or("unavailable")
            ),
        }
    }
}

pub(crate) struct StackRequest {
    pub time: u64,
    pub frames: Vec<(&'static str, u64)>,
}

pub(crate) fn decode(ips: &[u64]) -> Vec<(&'static str, u64)> {
    let mut context = "unknown";
    let mut frames = Vec::new();
    for &ip in ips {
        if ip >= (-4095i64) as u64 {
            context = match ip as i64 {
                -128 => "kernel",
                -512 => "user",
                -2176 => "guest-kernel",
                -2560 => "guest-user",
                _ => "unknown",
            };
        } else {
            frames.push((context, ip));
        }
    }
    frames.reverse();
    frames
}

pub(crate) struct Symbolizer {
    records: Vec<TaskRecord>,
    maps: Vec<MmapSlot>,
    // Per task generation: None means the bounded conflict analysis exhausted its budget.
    snapshot_conflicts: Vec<Option<Vec<(u64, u64)>>>,
    filenames: HashMap<u64, Vec<u8>>,
    kernel: PathBuf,
    #[cfg(test)]
    synthetic: bool,
}

impl Symbolizer {
    pub(crate) fn load(
        reader: &PmuFileReader,
        pid: u32,
        to: u64,
        records: &[TaskRecord],
    ) -> Result<Self> {
        let mut records = records.to_vec();
        bound_task_lifetimes(&mut records);
        records.retain(|record| record.id == pid && record.tgid == pid);
        let mut maps = read_mmap_slots_fifo(reader)?;
        maps.retain(|map| map.pid == pid && map.len != 0);
        let snapshot_conflicts = snapshot_conflicts(&records, &maps, 1_000_000);
        maps.retain(|map| map.time_ns < to);
        maps.sort_by_key(|map| map.time_ns);
        let filenames = match EmbeddedDictReader::open_metadata_filename(reader.pmu_file())? {
            Some(reader) => reader.read_filename_dict()?,
            None => HashMap::new(),
        };
        Ok(Self {
            records,
            maps,
            snapshot_conflicts,
            filenames,
            kernel: "/proc/kallsyms".into(),
            #[cfg(test)]
            synthetic: false,
        })
    }

    pub(crate) fn cache_epoch(&self, time: u64) -> (usize, usize) {
        (
            self.maps.partition_point(|map| map.time_ns <= time),
            self.records
                .iter()
                .map(|record| {
                    usize::from(record.fork_time_ns <= time)
                        + usize::from(record.exit_time_ns != 0 && record.exit_time_ns <= time)
                })
                .sum(),
        )
    }

    pub(crate) fn resolve(&self, requests: &[StackRequest]) -> Vec<Vec<Frame>> {
        let started = std::time::Instant::now();
        let mut result: Vec<Vec<Frame>> = requests
            .iter()
            .map(|request| {
                request
                    .frames
                    .iter()
                    .map(|&(context, ip)| Frame::unknown(context, ip, "unsupported context"))
                    .collect()
            })
            .collect();
        let mut order: Vec<_> = (0..requests.len()).collect();
        order.sort_by_key(|&index| requests[index].time);
        let mut active = BTreeMap::new();
        let mut cursor = 0;
        let mut groups: BTreeMap<PathBuf, BTreeMap<u64, Vec<(usize, usize)>>> = BTreeMap::new();
        let mut kernel: BTreeMap<u64, Vec<(usize, usize)>> = BTreeMap::new();
        let mut paths = HashMap::new();
        for index in order {
            let request = &requests[index];
            while cursor < self.maps.len() && self.maps[cursor].time_ns <= request.time {
                insert_mapping(&mut active, &self.maps[cursor], cursor);
                cursor += 1;
            }
            let mut records = self.records.iter().enumerate().filter(|(_, record)| {
                record.fork_time_ns <= request.time
                    && (record.exit_time_ns == 0 || request.time < record.exit_time_ns)
            });
            let record = records.next().filter(|_| records.next().is_none());
            for (frame, &(context, ip)) in request.frames.iter().enumerate() {
                #[cfg(test)]
                if self.synthetic {
                    let name = match context {
                        "kernel" => Some(("schedule_timeout", 0xffff00001000, None)),
                        "user"
                            if record.is_some_and(|(_, record)| !record.has_exec())
                                && (0x401200..0x401300).contains(&ip) =>
                        {
                            Some(("worker_tick", 0x401200, Some("worker")))
                        }
                        _ => None,
                    };
                    if let Some((name, address, module)) = name {
                        let value = &mut result[index][frame];
                        value.name = Some(name.into());
                        value.address = Some(format!("0x{address:x}"));
                        value.offset = Some(format!("0x{:x}", ip - address));
                        value.module = module.map(Into::into);
                        value.reason = None;
                    }
                    continue;
                }
                if context == "kernel" {
                    kernel.entry(ip).or_default().push((index, frame));
                    continue;
                }
                if context != "user" {
                    continue;
                }
                let value = &mut result[index][frame];
                value.reason = Some("historical mapping unavailable or ambiguous".into());
                let Some((record_id, record)) = record.filter(|(_, record)| !record.has_exec())
                else {
                    continue;
                };
                let conflict = match self.snapshot_conflicts.get(record_id) {
                    Some(None) => Some("snapshot conflict analysis budget exceeded"),
                    Some(Some(ranges)) => ranges
                        .partition_point(|&(start, _)| start <= ip)
                        .checked_sub(1)
                        .filter(|&i| ip < ranges[i].1)
                        .map(|_| "zero-time snapshot conflicts with historical mapping"),
                    None => None,
                };
                if let Some(reason) = conflict {
                    value.reason = Some(reason.into());
                    continue;
                }
                let Some((_, &(end, map_id))) = active
                    .range(..=ip)
                    .next_back()
                    .filter(|(_, (end, _))| ip < *end)
                else {
                    continue;
                };
                let _ = end;
                let map = &self.maps[map_id];
                let matches = match (record.snapshot_identity(), map.snapshot_identity()) {
                    (Some(task), Some(mapping)) => same_snapshot_identity(task, mapping),
                    (_, None) => map.time_ns != 0,
                    _ => false,
                };
                if !matches
                    || map.is_exec == 0
                    || (map.time_ns != 0 && map.time_ns < record.fork_time_ns)
                {
                    continue;
                }
                let Some(offset) = ip
                    .checked_sub(map.addr)
                    .and_then(|offset| offset.checked_add(map.pgoff))
                else {
                    continue;
                };
                let path = paths.entry(map.filename_fp).or_insert_with(|| {
                    self.filenames.get(&map.filename_fp).and_then(|bytes| {
                        let len = bytes
                            .iter()
                            .position(|&byte| byte == 0)
                            .unwrap_or(bytes.len());
                        checked_path(Path::new(std::ffi::OsStr::from_bytes(&bytes[..len])))
                    })
                });
                let Some(path) = path else {
                    value.reason = Some("ELF missing, unsafe path or size limit".into());
                    continue;
                };
                groups
                    .entry(path.clone())
                    .or_default()
                    .entry(offset)
                    .or_default()
                    .push((index, frame));
            }
        }
        let unique: usize = groups.values().map(BTreeMap::len).sum::<usize>() + kernel.len();
        for (path, offsets) in &groups {
            // Keep only one module's library cache alive, with bounded query batches.
            let resolver = native_symbolizer();
            let identity = file_identity(path);
            let entries: Vec<_> = offsets.iter().collect();
            for chunk in entries.chunks(4096) {
                let batch: BTreeMap<_, _> = chunk
                    .iter()
                    .map(|(address, destinations)| (**address, (*destinations).clone()))
                    .collect();
                let addresses: Vec<_> = batch.keys().copied().collect();
                let mut elf = Elf::new(path);
                let source = Source::Elf(elf.clone());
                let symbols = resolver
                    .symbolize(&source, Input::FileOffset(&addresses))
                    .or_else(|_| {
                        elf.debug_syms = false;
                        resolver.symbolize(&Source::Elf(elf), Input::FileOffset(&addresses))
                    });
                let symbols = supplement_build_id(
                    path,
                    &addresses,
                    symbols,
                    Path::new("/usr/lib/debug/.build-id"),
                );
                if identity.is_some() && identity == file_identity(path) {
                    apply_symbols(&mut result, &batch, symbols, Some(path));
                } else {
                    for destinations in batch.values() {
                        for &(stack, frame) in destinations {
                            result[stack][frame].reason =
                                Some("ELF changed during symbolization".into());
                        }
                    }
                }
            }
        }
        if !kernel.is_empty() {
            let source = Source::Kernel(Kernel {
                kallsyms: MaybeDefault::Some(self.kernel.clone()),
                vmlinux: MaybeDefault::None,
                debug_syms: false,
                ..Kernel::default()
            });
            let resolver = native_symbolizer();
            let addresses: Vec<_> = kernel.keys().copied().collect();
            apply_symbols(
                &mut result,
                &kernel,
                resolver.symbolize(&source, Input::AbsAddr(&addresses)),
                None,
            );
        }
        log::debug!(
            "[timeline/symbol] stacks={} unique_addresses={} modules={} elapsed={:?}",
            requests.len(),
            unique,
            groups.len(),
            started.elapsed()
        );
        result
    }

    #[cfg(test)]
    pub(crate) fn synthetic() -> Self {
        Self {
            records: vec![TaskRecord {
                id: 10,
                tgid: 10,
                ..TaskRecord::ZERO
            }],
            maps: Vec::new(),
            snapshot_conflicts: Vec::new(),
            filenames: HashMap::new(),
            kernel: PathBuf::new(),
            synthetic: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn snapshot_fixture(
        records: &[TaskRecord],
        to: u64,
        make_maps: impl FnOnce(MmapSlot, u64) -> Vec<MmapSlot>,
    ) -> (Self, u64) {
        use super::allocator::FILENAME_MAGIC;
        use super::core::pmu_file::{FileLayoutConfig, PmuFile, PmuFileHeader};
        use object::{Object, ObjectSegment, ObjectSymbol, SymbolKind};
        let executable = std::env::current_exe().unwrap();
        let bytes = std::fs::read(&executable).unwrap();
        let elf = object::File::parse(bytes.as_slice()).unwrap();
        let symbol = elf
            .symbols()
            .find(|symbol| {
                symbol.is_definition() && symbol.kind() == SymbolKind::Text && symbol.size() > 1
            })
            .unwrap();
        let segment = elf
            .segments()
            .find(|segment| {
                symbol.address() >= segment.address()
                    && symbol.address() - segment.address() < segment.file_range().1
            })
            .unwrap();
        let (pgoff, len) = segment.file_range();
        let ip = 0x10000000 + symbol.address() - segment.address();
        let maps = make_maps(
            MmapSlot {
                pid: 10,
                addr: 0x10000000,
                len,
                pgoff,
                filename_fp: 9,
                is_exec: 1,
                _reserved: [100, 0],
                ..MmapSlot::ZERO
            },
            ip,
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.pmu");
        let config = FileLayoutConfig {
            ring_buffer_size_mb: 1,
            task_index_max_records: 32,
            task_index_max_mmap: 32,
            metadata_filename_ring_mb: 1,
            ..FileLayoutConfig::default()
        };
        let mut file = PmuFile::create(&path, &config, &PmuFileHeader::default()).unwrap();
        let region = file
            .mmap_region(
                file.header().task_mmap_pool_offset,
                file.header().task_mmap_pool_max as u64 * 64,
            )
            .unwrap();
        assert!(maps.len() <= file.header().task_mmap_pool_max as usize);
        for (index, map) in maps.iter().enumerate() {
            unsafe {
                std::ptr::write_unaligned(
                    region.as_mut_ptr().add(index * 64).cast::<MmapSlot>(),
                    *map,
                );
            }
        }
        drop(region);
        file.header_mut().task_mmap_write_pos = maps.len() as u64;
        let mut filename = executable.as_os_str().as_bytes().to_vec();
        filename.push(0);
        let mut entry = Vec::new();
        entry.extend_from_slice(&FILENAME_MAGIC.to_ne_bytes());
        entry.extend_from_slice(&(filename.len() as u32).to_ne_bytes());
        entry.extend_from_slice(&9u64.to_ne_bytes());
        entry.extend_from_slice(&filename);
        let region = file.mmap_metadata_filename_region().unwrap().unwrap();
        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), region.as_mut_ptr(), entry.len());
        }
        drop(region);
        file.flush_header().unwrap();
        drop(file);
        let reader = PmuFileReader::open(&path).unwrap();
        (Self::load(&reader, 10, to, records).unwrap(), ip)
    }

    #[cfg(test)]
    pub(crate) fn snapshot_record(identity: u64) -> TaskRecord {
        use super::task_event_index::TaskEventIndex;
        let mut records = vec![TaskRecord::ZERO; 32];
        let mut index =
            unsafe { TaskEventIndex::init(records.as_mut_ptr(), 32, None, 0, 1, false, 0) };
        index.on_snapshot(10, 10, 0, identity);
        records[10]
    }

    #[cfg(test)]
    pub(crate) fn replace_test_lifetimes(&mut self) {
        self.records[0].exit_time_ns = 20;
        let mut next = self.records[0];
        next.fork_time_ns = 30;
        next.exit_time_ns = 0;
        next.flags |= super::task_event_index::PID_FLAG_HAS_EXEC;
        self.records.push(next);
    }
}

fn snapshot_conflicts(
    records: &[TaskRecord],
    maps: &[MmapSlot],
    mut budget: usize,
) -> Vec<Option<Vec<(u64, u64)>>> {
    let mut result = vec![Some(Vec::new()); records.len()];
    if !maps.iter().any(|map| map.time_ns == 0) {
        return result;
    }
    for (record_id, record) in records.iter().enumerate() {
        let Some(remaining) = budget.checked_sub(maps.len()) else {
            result[record_id] = None;
            continue;
        };
        budget = remaining;
        let mut ids: Vec<_> = maps
            .iter()
            .enumerate()
            .filter(|(_, map)| {
                map.pid == record.id
                    && map.len != 0
                    && match (record.snapshot_identity(), map.snapshot_identity()) {
                        (Some(task), Some(mapping)) => same_snapshot_identity(task, mapping),
                        (_, None) => true,
                        _ => false,
                    }
                    && (map.time_ns == 0
                        || (map.time_ns >= record.fork_time_ns
                            && (record.exit_time_ns == 0 || map.time_ns < record.exit_time_ns)))
            })
            .map(|(id, _)| id)
            .collect();
        if !ids.iter().any(|&id| maps[id].time_ns == 0) {
            continue;
        }
        ids.sort_unstable_by_key(|&id| (maps[id].addr, id));
        let mut active = [BTreeMap::<(u64, usize), ()>::new(), BTreeMap::new()];
        let mut ranges = Vec::new();
        'scan: for id in ids {
            let map = &maps[id];
            let end = map.addr.saturating_add(map.len);
            for set in &mut active {
                while set
                    .first_key_value()
                    .is_some_and(|(&(end, _), _)| end <= map.addr)
                {
                    set.pop_first();
                }
            }
            // Runtime/runtime updates have known times; only pairs involving a snapshot matter.
            let sets = if map.time_ns == 0 {
                &active[..]
            } else {
                &active[..1]
            };
            for set in sets {
                for &(old_end, other_id) in set.keys() {
                    let Some(remaining) = budget.checked_sub(1) else {
                        result[record_id] = None;
                        break 'scan;
                    };
                    budget = remaining;
                    let other = &maps[other_id];
                    let later = if id > other_id { map } else { other };
                    if later.time_ns != 0 {
                        continue;
                    }
                    let start = map.addr.max(other.addr);
                    let end = end.min(old_end);
                    let offset = map.pgoff.checked_add(start - map.addr);
                    let other_offset = other.pgoff.checked_add(start - other.addr);
                    if map.filename_fp != other.filename_fp
                        || map.is_exec != other.is_exec
                        || map.addr.checked_add(map.len).is_none()
                        || other.addr.checked_add(other.len).is_none()
                        || offset.is_none()
                        || offset != other_offset
                    {
                        ranges.push((start, end));
                    }
                }
            }
            if end > map.addr {
                active[usize::from(map.time_ns != 0)].insert((end, id), ());
            }
        }
        if result[record_id].is_none() {
            continue;
        }
        ranges.sort_unstable();
        let merged = result[record_id].as_mut().unwrap();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut().filter(|last| last.1 >= start) {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
    }
    log::debug!(
        "[timeline/symbol] snapshot_conflict_ranges={} budget_exhausted_generations={}",
        result.iter().flatten().map(Vec::len).sum::<usize>(),
        result.iter().filter(|ranges| ranges.is_none()).count()
    );
    result
}

fn native_symbolizer() -> blazesym::symbolize::Symbolizer {
    blazesym::symbolize::Symbolizer::builder()
        .enable_code_info(false)
        .enable_inlined_fns(false)
        .enable_demangling(true)
        .enable_auto_reload(false)
        .build()
}

fn apply_symbols(
    result: &mut [Vec<Frame>],
    offsets: &BTreeMap<u64, Vec<(usize, usize)>>,
    symbols: blazesym::Result<Vec<Symbolized<'_>>>,
    path: Option<&Path>,
) {
    for ((_, destinations), symbol) in offsets.iter().zip(match symbols {
        Ok(symbols) => symbols,
        Err(error) => {
            for destinations in offsets.values() {
                for &(stack, frame) in destinations {
                    result[stack][frame].reason =
                        Some(format!("symbol source unavailable: {error}"));
                }
            }
            return;
        }
    }) {
        for &(stack, frame) in destinations {
            let value = &mut result[stack][frame];
            match &symbol {
                Symbolized::Sym(symbol) => {
                    value.name = Some(symbol.name.to_string());
                    value.query =
                        format!("0x{:x}", symbol.addr.saturating_add(symbol.offset as u64));
                    value.address = Some(format!("0x{:x}", symbol.addr));
                    value.offset = Some(format!("0x{:x}", symbol.offset));
                    value.module = path
                        .map(|path| path.to_string_lossy().into_owned())
                        .or_else(|| {
                            symbol
                                .module
                                .as_ref()
                                .map(|module| module.to_string_lossy().into_owned())
                        });
                    value.reason = None;
                }
                Symbolized::Unknown(reason) => value.reason = Some(format!("{reason:?}")),
            }
        }
    }
}

fn supplement_build_id<'a>(
    path: &Path,
    offsets: &[u64],
    symbols: blazesym::Result<Vec<Symbolized<'a>>>,
    root: &Path,
) -> blazesym::Result<Vec<Symbolized<'a>>> {
    use blazesym::helper::{ElfResolver, read_elf_build_id};
    use blazesym::symbolize::TranslateFileOffset;
    let mut symbols = symbols?;
    if !symbols
        .iter()
        .any(|symbol| matches!(symbol, Symbolized::Unknown(_)))
    {
        return Ok(symbols);
    }
    let Some(id) = read_elf_build_id(&path)
        .ok()
        .flatten()
        .filter(|id| id.len() >= 2 && id.len() <= 64)
    else {
        return Ok(symbols);
    };
    let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
    let debug = root.join(&hex[..2]).join(format!("{}.debug", &hex[2..]));
    if read_elf_build_id(&debug).ok().flatten().as_deref() != Some(id.as_ref()) {
        return Ok(symbols);
    }
    let Ok(original) = ElfResolver::open(path) else {
        return Ok(symbols);
    };
    let addresses: Vec<_> = offsets
        .iter()
        .map(|&offset| {
            original
                .file_offset_to_virt_offset(offset)
                .ok()
                .flatten()
                .unwrap_or(u64::MAX)
        })
        .collect();
    let resolver = native_symbolizer();
    if let Ok(extra) =
        resolver.symbolize(&Source::Elf(Elf::new(debug)), Input::VirtOffset(&addresses))
    {
        for (symbol, extra) in symbols.iter_mut().zip(extra) {
            if matches!(symbol, Symbolized::Unknown(_))
                && let Symbolized::Sym(extra) = extra
            {
                *symbol = Symbolized::Sym(extra.into_owned());
            }
        }
    }
    Ok(symbols)
}

fn file_identity(path: &Path) -> Option<(u64, u64, u64, i64, i64)> {
    let metadata = path.metadata().ok()?;
    Some((
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    ))
}

fn checked_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    if ["/proc", "/sys", "/dev"]
        .iter()
        .any(|root| path.starts_with(root))
    {
        return None;
    }
    let metadata = path.metadata().ok()?;
    // Local ELF/debug files are trusted; this is not a sandbox for hostile inputs.
    (metadata.is_file() && metadata.len() <= 256 * 1024 * 1024).then_some(path)
}

fn insert_mapping(active: &mut BTreeMap<u64, (u64, usize)>, map: &MmapSlot, id: usize) {
    let Some(end) = map.addr.checked_add(map.len) else {
        // A malformed latest mapping must not expose an older symbol source.
        active.retain(|&start, value| {
            if start >= map.addr {
                return false;
            }
            if value.0 > map.addr {
                value.0 = map.addr;
            }
            true
        });
        return;
    };
    let mut overlaps: Vec<_> = active
        .range(map.addr..end)
        .map(|(&start, &value)| (start, value))
        .collect();
    if let Some((&start, &value)) = active
        .range(..map.addr)
        .next_back()
        .filter(|(_, (end, _))| *end > map.addr)
    {
        overlaps.push((start, value));
    }
    for (start, (old_end, old_id)) in overlaps {
        active.remove(&start);
        if start < map.addr {
            active.insert(start, (map.addr, old_id));
        }
        if old_end > end {
            active.insert(end, (old_end, old_id));
        }
    }
    active.insert(map.addr, (end, id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "explicit cold/hot native symbol batch measurement"]
    fn measure_native_symbol_batches() {
        use object::{Object, ObjectSegment, ObjectSymbol};
        let path = std::env::current_exe().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let elf = object::File::parse(bytes.as_slice()).unwrap();
        let symbol = elf
            .symbols()
            .find(|symbol| {
                symbol.is_definition()
                    && symbol.kind() == object::SymbolKind::Text
                    && symbol.size() > 1
            })
            .unwrap();
        let segment = elf
            .segments()
            .find(|segment| {
                symbol.address() >= segment.address()
                    && symbol.address() - segment.address() < segment.file_range().1
            })
            .unwrap();
        let (pgoff, len) = segment.file_range();
        let ip = 0x10000000 + symbol.address() - segment.address();
        let mut symbols = Symbolizer::synthetic();
        symbols.synthetic = false;
        symbols.maps = vec![MmapSlot {
            pid: 10,
            addr: 0x10000000,
            len,
            pgoff,
            time_ns: 1,
            is_exec: 1,
            filename_fp: 7,
            ..MmapSlot::ZERO
        }];
        symbols
            .filenames
            .insert(7, path.as_os_str().as_bytes().to_vec());
        let requests: Vec<_> = (0..100_000)
            .map(|index| StackRequest {
                time: 10,
                frames: vec![("user", ip + index % 2)],
            })
            .collect();
        for iteration in 0..3 {
            let started = std::time::Instant::now();
            let frames = symbols.resolve(&requests);
            assert!(frames.iter().all(|stack| stack[0].name.is_some()));
            println!(
                "native_batch iteration={iteration} requests={} unique_ips=2 elapsed_us={}",
                requests.len(),
                started.elapsed().as_micros()
            );
        }
    }

    #[test]
    fn remap_splits_old_interval_and_shadows_even_unknown_file() {
        let mut active = BTreeMap::new();
        insert_mapping(
            &mut active,
            &MmapSlot {
                addr: 100,
                len: 100,
                ..MmapSlot::ZERO
            },
            0,
        );
        insert_mapping(
            &mut active,
            &MmapSlot {
                addr: 120,
                len: 20,
                ..MmapSlot::ZERO
            },
            1,
        );
        assert_eq!(
            active.into_iter().collect::<Vec<_>>(),
            [(100, (120, 0)), (120, (140, 1)), (140, (200, 0))]
        );
    }

    #[test]
    fn overflowing_latest_mapping_invalidates_older_sources() {
        let mut active = BTreeMap::new();
        insert_mapping(
            &mut active,
            &MmapSlot {
                addr: 100,
                len: 100,
                ..MmapSlot::ZERO
            },
            0,
        );
        insert_mapping(
            &mut active,
            &MmapSlot {
                addr: 120,
                len: u64::MAX,
                ..MmapSlot::ZERO
            },
            1,
        );
        assert_eq!(active.into_iter().collect::<Vec<_>>(), [(100, (120, 0))]);
    }

    #[test]
    fn contexts_and_identity_keys_do_not_merge_offsets_or_modules() {
        assert_eq!(
            decode(&[(-128i64) as u64, 123, (-2560i64) as u64, 456]),
            [("guest-user", 456), ("kernel", 123)]
        );
        let mut a = Frame::unknown("user", 123, "missing");
        a.name = Some("worker".into());
        a.address = Some("0x100".into());
        a.module = Some("/a".into());
        let mut b = a.clone();
        b.ip = "0x124".into();
        b.offset = Some("0x24".into());
        assert_eq!(a.key(), b.key());
        b.module = Some("/b".into());
        assert_ne!(a.key(), b.key());
    }

    #[test]
    fn unknown_build_id_only_symbols_use_original_virtual_address() {
        use blazesym::helper::read_elf_build_id;
        use object::{Object, ObjectSegment, ObjectSymbol};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fixture");
        std::fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let elf = object::File::parse(bytes.as_slice()).unwrap();
        let symbol = elf
            .symbols()
            .find(|symbol| {
                symbol.is_definition()
                    && symbol.kind() == object::SymbolKind::Text
                    && symbol.size() > 0
            })
            .unwrap();
        let segment = elf
            .segments()
            .find(|segment| {
                symbol.address() >= segment.address()
                    && symbol.address() - segment.address() < segment.file_range().1
            })
            .unwrap();
        let offset = symbol.address() - segment.address() + segment.file_range().0;
        let id = read_elf_build_id(&path).unwrap().unwrap();
        let hex: String = id.iter().map(|byte| format!("{byte:02x}")).collect();
        let root = directory.path().join("build-id");
        std::fs::create_dir_all(root.join(&hex[..2])).unwrap();
        let debug = root.join(&hex[..2]).join(format!("{}.debug", &hex[2..]));
        assert!(
            std::process::Command::new("objcopy")
                .args(["--only-keep-debug"])
                .arg(&path)
                .arg(&debug)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("objcopy")
                .args(["--strip-all"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let resolver = native_symbolizer();
        let source = Source::Elf(Elf::new(&path));
        let symbols = resolver
            .symbolize(&source, Input::FileOffset(&[offset]))
            .unwrap();
        assert!(matches!(symbols[0], Symbolized::Unknown(_)));
        let symbols = supplement_build_id(&path, &[offset], Ok(symbols), &root).unwrap();
        let Symbolized::Sym(resolved) = &symbols[0] else {
            panic!("build-id-only should resolve");
        };
        assert_eq!(resolved.addr, symbol.address());
        assert_eq!(resolved.offset, 0);
        std::fs::copy("/bin/true", &debug).unwrap();
        let symbols = supplement_build_id(
            &path,
            &[offset],
            resolver.symbolize(&source, Input::FileOffset(&[offset])),
            &root,
        )
        .unwrap();
        assert!(
            matches!(symbols[0], Symbolized::Unknown(_)),
            "mismatched build-id must not resolve"
        );
    }

    #[test]
    fn temporal_queries_reject_shadowed_unknown_and_exec_maps() {
        let mut resolver = Symbolizer::synthetic();
        resolver.synthetic = false;
        resolver.maps = vec![
            MmapSlot {
                pid: 10,
                addr: 100,
                len: 100,
                time_ns: 10,
                is_exec: 1,
                filename_fp: 1,
                ..MmapSlot::ZERO
            },
            MmapSlot {
                pid: 10,
                addr: 120,
                len: 20,
                time_ns: 20,
                is_exec: 1,
                filename_fp: 2,
                ..MmapSlot::ZERO
            },
        ];
        resolver.filenames.insert(1, b"/dev/null".to_vec());
        let result = resolver.resolve(&[
            StackRequest {
                time: 15,
                frames: vec![("user", 125)],
            },
            StackRequest {
                time: 25,
                frames: vec![("user", 125)],
            },
            StackRequest {
                time: 5,
                frames: vec![("user", 125), ("guest-user", 125)],
            },
        ]);
        assert!(result.iter().flatten().all(|frame| frame.name.is_none()));
        resolver.records[0].flags |= super::super::task_event_index::PID_FLAG_HAS_EXEC;
        assert_eq!(
            resolver.resolve(&[StackRequest {
                time: 25,
                frames: vec![("user", 125)]
            }])[0][0]
                .reason
                .as_deref(),
            Some("historical mapping unavailable or ambiguous")
        );
    }

    #[test]
    fn restarted_snapshot_conflict_is_unknown_before_and_after_restart() {
        let (resolver, ip) =
            Symbolizer::snapshot_fixture(&[Symbolizer::snapshot_record(100)], 400, |map, ip| {
                vec![
                    MmapSlot {
                        time_ns: 100,
                        ..map
                    },
                    MmapSlot {
                        addr: ip,
                        len: 1,
                        filename_fp: 99,
                        ..map
                    },
                ]
            });
        let requests: Vec<_> = [50, 150, 300]
            .into_iter()
            .map(|time| StackRequest {
                time,
                frames: vec![("user", ip), ("user", ip + 1)],
            })
            .collect();
        let frames = resolver.resolve(&requests);
        assert!(
            frames.iter().all(|stack| stack[0].name.is_none()),
            "ambiguous snapshot must not resolve an old ELF"
        );
        for stack in &frames {
            assert_eq!(
                stack[0].reason.as_deref(),
                Some("zero-time snapshot conflicts with historical mapping")
            );
        }
        assert!(
            frames[1][1].name.is_some(),
            "non-overlapping native ELF still resolves"
        );
        assert!(frames[2][1].name.is_some());
    }

    #[test]
    fn normal_startup_snapshot_then_runtime_mapping_still_resolves() {
        let (resolver, ip) =
            Symbolizer::snapshot_fixture(&[Symbolizer::snapshot_record(100)], 400, |map, _| {
                vec![
                    MmapSlot {
                        filename_fp: 99,
                        ..map
                    },
                    MmapSlot {
                        time_ns: 100,
                        ..map
                    },
                ]
            });
        let frames = resolver.resolve(&[StackRequest {
            time: 300,
            frames: vec![("user", ip)],
        }]);
        assert!(frames[0][0].name.is_some());
    }

    #[test]
    fn snapshot_conflict_evidence_survives_window_cropping() {
        for time in [100, 101] {
            let (resolver, ip) =
                Symbolizer::snapshot_fixture(&[Symbolizer::snapshot_record(100)], 100, |map, _| {
                    vec![
                        MmapSlot {
                            time_ns: time,
                            filename_fp: 99,
                            ..map
                        },
                        map,
                    ]
                });
            let frame = &resolver.resolve(&[StackRequest {
                time: 50,
                frames: vec![("user", ip)],
            }])[0][0];
            assert!(
                frame.name.is_none(),
                "window-out runtime cannot hide the contradictory snapshot"
            );
            assert_eq!(
                frame.reason.as_deref(),
                Some("zero-time snapshot conflicts with historical mapping")
            );
        }
    }

    #[test]
    fn snapshot_source_equivalence_and_conflict_types() {
        let record = Symbolizer::snapshot_record(100);
        for kind in [0, 1, 2, 3, 4] {
            let (resolver, ip) = Symbolizer::snapshot_fixture(&[record], 400, |map, ip| {
                let offset = map.pgoff + ip - map.addr;
                let mut snapshot = MmapSlot {
                    addr: ip,
                    len: 1,
                    pgoff: offset,
                    ..map
                };
                match kind {
                    1 => snapshot.pgoff += 1,
                    2 => snapshot.is_exec = 0,
                    3 => snapshot.filename_fp = 99,
                    4 => {
                        snapshot.addr = map.addr;
                        snapshot.pgoff = map.pgoff;
                        snapshot.len = u64::MAX;
                    }
                    _ => (),
                }
                vec![
                    map,
                    MmapSlot {
                        time_ns: 100,
                        ..map
                    },
                    snapshot,
                ]
            });
            let requests: Vec<_> = [50, 150]
                .into_iter()
                .map(|time| StackRequest {
                    time,
                    frames: vec![("user", ip)],
                })
                .collect();
            for stack in resolver.resolve(&requests) {
                let frame = &stack[0];
                if kind == 0 {
                    assert!(
                        frame.name.is_some(),
                        "same source with a split extent must stay resolvable"
                    );
                } else {
                    assert!(frame.name.is_none());
                    assert_eq!(
                        frame.reason.as_deref(),
                        Some("zero-time snapshot conflicts with historical mapping")
                    );
                }
            }
        }
        let (resolver, ip) = Symbolizer::snapshot_fixture(&[record], 400, |map, _| {
            vec![
                MmapSlot {
                    filename_fp: 99,
                    ..map
                },
                map,
            ]
        });
        assert!(
            resolver.resolve(&[StackRequest {
                time: 50,
                frames: vec![("user", ip)]
            }])[0][0]
                .name
                .is_none(),
            "two contradictory zero-time snapshots have no historical order"
        );
    }

    #[test]
    fn snapshot_conflicts_are_isolated_by_task_identity() {
        let mut old = Symbolizer::snapshot_record(100);
        old.exit_time_ns = 200;
        let mut current = Symbolizer::snapshot_record(200);
        current.fork_time_ns = 200;
        let (resolver, ip) = Symbolizer::snapshot_fixture(&[old, current], 400, |map, _| {
            vec![
                MmapSlot {
                    time_ns: 100,
                    ..map
                },
                MmapSlot {
                    filename_fp: 99,
                    ..map
                },
                MmapSlot {
                    time_ns: 250,
                    _reserved: [200, 0],
                    ..map
                },
            ]
        });
        let frames = resolver.resolve(&[
            StackRequest {
                time: 199,
                frames: vec![("user", ip)],
            },
            StackRequest {
                time: 250,
                frames: vec![("user", ip)],
            },
        ]);
        assert!(frames[0][0].name.is_none());
        assert!(
            frames[1][0].name.is_some(),
            "PID reuse must not spread conflict into the next identity"
        );
        let (resolver, ip) = Symbolizer::snapshot_fixture(&[current], 400, |map, _| {
            vec![
                MmapSlot {
                    time_ns: 100,
                    filename_fp: 99,
                    ..map
                },
                MmapSlot {
                    _reserved: [200, 0],
                    ..map
                },
                MmapSlot {
                    time_ns: 250,
                    _reserved: [200, 0],
                    ..map
                },
            ]
        });
        assert_eq!(resolver.snapshot_conflicts, vec![Some(Vec::new())]);
        assert!(
            resolver.resolve(&[StackRequest {
                time: 300,
                frames: vec![("user", ip)]
            }])[0][0]
                .name
                .is_some()
        );
        let (resolver, ip) =
            Symbolizer::snapshot_fixture(&[Symbolizer::snapshot_record(100)], 400, |map, _| {
                vec![
                    MmapSlot {
                        time_ns: 100,
                        ..map
                    },
                    MmapSlot {
                        filename_fp: 99,
                        _reserved: [0, 0],
                        ..map
                    },
                ]
            });
        assert!(
            resolver.resolve(&[StackRequest {
                time: 300,
                frames: vec![("user", ip)]
            }])[0][0]
                .name
                .is_none(),
            "missing snapshot identity must not expose the older runtime mapping"
        );
    }

    #[test]
    fn bounded_snapshot_analysis_never_returns_partial_conflicts() {
        let record = Symbolizer::snapshot_record(100);
        let (mut resolver, ip) = Symbolizer::snapshot_fixture(&[record], 400, |map, _| {
            vec![
                MmapSlot {
                    time_ns: 100,
                    ..map
                },
                map,
            ]
        });
        assert_eq!(
            snapshot_conflicts(&[record], &resolver.maps, 3),
            vec![Some(Vec::new())]
        );
        // Time sorting cannot recreate FIFO evidence; this case only exercises bounded failure.
        resolver.snapshot_conflicts = snapshot_conflicts(&[record], &resolver.maps, 2);
        let frame = &resolver.resolve(&[StackRequest {
            time: 300,
            frames: vec![("user", ip)],
        }])[0][0];
        assert!(frame.name.is_none());
        assert_eq!(
            frame.reason.as_deref(),
            Some("snapshot conflict analysis budget exceeded")
        );
        let maps: Vec<_> = (0..4096)
            .map(|id| MmapSlot {
                pid: 10,
                addr: 100,
                len: 10,
                time_ns: u64::from(id % 2 == 0),
                filename_fp: id,
                _reserved: [100, 0],
                ..MmapSlot::ZERO
            })
            .collect();
        for budget in [8192, 1_000_000] {
            let started = std::time::Instant::now();
            assert_eq!(snapshot_conflicts(&[record], &maps, budget), vec![None]);
            println!(
                "snapshot_overlap maps={} budget={budget} elapsed_us={}",
                maps.len(),
                started.elapsed().as_micros()
            );
        }
        let normal: Vec<_> = maps
            .iter()
            .enumerate()
            .map(|(id, map)| MmapSlot {
                addr: id as u64 * 16,
                ..*map
            })
            .collect();
        let started = std::time::Instant::now();
        assert_eq!(
            snapshot_conflicts(&[record], &normal, 1_000_000),
            vec![Some(Vec::new())]
        );
        println!(
            "snapshot_nonoverlap maps={} elapsed_us={}",
            normal.len(),
            started.elapsed().as_micros()
        );
    }

    #[test]
    fn snapshot_address_sweep_matches_pairwise_conflict_oracle() {
        let record = Symbolizer::snapshot_record(100);
        for seed in 0..64 {
            let maps: Vec<_> = (0..12)
                .map(|id| MmapSlot {
                    pid: 10,
                    addr: 100 + (seed * 13 + id * 17) % 40,
                    len: 1 + (seed * 7 + id * 11) % 20,
                    pgoff: id % 3,
                    filename_fp: id % 2,
                    is_exec: (id % 2) as u32,
                    time_ns: if (id + seed) % 3 == 0 { 0 } else { 100 + id },
                    _reserved: [100, 0],
                    ..MmapSlot::ZERO
                })
                .collect();
            let ranges = snapshot_conflicts(&[record], &maps, 10_000)
                .remove(0)
                .unwrap();
            for ip in 100..160 {
                let expected = maps.iter().enumerate().any(|(id, later)| {
                    later.time_ns == 0
                        && later.addr <= ip
                        && ip < later.addr + later.len
                        && maps[..id].iter().any(|old| {
                            old.addr <= ip
                                && ip < old.addr + old.len
                                && (old.filename_fp != later.filename_fp
                                    || old.is_exec != later.is_exec
                                    || old.pgoff + ip - old.addr != later.pgoff + ip - later.addr)
                        })
                });
                let actual = ranges.iter().any(|&(start, end)| start <= ip && ip < end);
                assert_eq!(actual, expected, "seed={seed} ip={ip}");
            }
        }
    }

    #[test]
    fn special_paths_and_relative_paths_are_rejected() {
        assert!(checked_path(Path::new("relative")).is_none());
        assert!(checked_path(Path::new("/tmp/../dev/null")).is_none());
        let directory = tempfile::tempdir().unwrap();
        let alias = directory.path().join("alias");
        std::os::unix::fs::symlink("/dev/null", &alias).unwrap();
        assert!(checked_path(&alias).is_none());
    }
}
