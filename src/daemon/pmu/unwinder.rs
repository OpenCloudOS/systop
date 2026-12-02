// DWARF-based stack unwinder for live unwind in reader threads.
//
// Uses gimli to parse .eh_frame sections from ELF files and perform
// frame-by-frame stack unwinding using register state and stack memory
// snapshots captured via PERF_SAMPLE_REGS_USER + PERF_SAMPLE_STACK_USER.
//
// Key design decisions:
// - ELF .eh_frame data is cached per (path, inode) to avoid repeated disk I/O
// - gimli::UnwindContext is reused across samples to avoid allocation
// - Stack data is read from a Vec<u8> copied from the ring buffer
// - On any error, the caller falls back to kernel FP callchain (graceful degradation)

#[cfg(feature = "ebpf")]
use std::collections::HashMap;
#[cfg(feature = "ebpf")]
use std::fs;
#[cfg(feature = "ebpf")]
use std::path::Path;
use std::path::PathBuf;

use anyhow::{Result, bail};

#[cfg(feature = "ebpf")]
use gimli::{
    BaseAddresses, CieOrFde, EhFrame, LittleEndian, RegisterRule, UnwindContext, UnwindSection,
};
#[cfg(feature = "ebpf")]
use object::{Object, ObjectSection};

#[cfg(feature = "ebpf")]
use crate::daemon::pmu::util::read_proc_maps;

use super::perf::{DWARF_REGS_COUNT, DwarfSampleData, MAX_CALLCHAIN_DEPTH, MemMapping};

/// PERF_CONTEXT markers from the kernel (used to separate kernel/user callchain).
/// Values from <linux/perf_event.h>:
///   PERF_CONTEXT_KERNEL = (__u64)-128
///   PERF_CONTEXT_USER   = (__u64)-512
const PERF_CONTEXT_KERNEL: u64 = (-128_i64) as u64; // 0xffffffffffffff80
const PERF_CONTEXT_USER: u64 = (-512_i64) as u64; // 0xfffffffffffffe00

/// Register indices into DwarfSampleData.regs[] array.
/// These correspond to the bit order in DWARF_REGS_MASK:
/// bit 6 (RBP) -> index 0, bit 7 (RSP) -> index 1, bit 8 (RIP) -> index 2
const REG_IDX_RBP: usize = 0;
const REG_IDX_RSP: usize = 1;
const REG_IDX_RIP: usize = 2;

/// x86_64 DWARF register numbers (from DWARF spec / System V ABI)
const DWARF_X86_64_RBP: u16 = 6;
const DWARF_X86_64_RSP: u16 = 7;
const DWARF_X86_64_RIP: u16 = 16; // Return address register

/// Maximum number of ELF files to cache before LRU eviction
const MAX_ELF_CACHE_SIZE: usize = 1024;

/// Cached .eh_frame data for a single ELF file.
#[cfg(feature = "ebpf")]
struct EhFrameData {
    /// Raw .eh_frame section bytes (owned)
    data: Vec<u8>,
    /// Virtual address of the .eh_frame section in the ELF file.
    /// Required for PC-relative FDE address decoding.
    eh_frame_vaddr: u64,
    /// Load bias: difference between the first LOAD segment's p_vaddr and p_offset.
    /// Used to convert a file offset to an ELF virtual address for FDE lookup.
    /// For ET_DYN (PIE/shared lib): typically 0 (p_vaddr == p_offset == 0).
    /// For ET_EXEC: typically 0x400000 on x86_64 (p_vaddr=0x400000, p_offset=0).
    load_bias: u64,
    /// Last access counter (for LRU eviction)
    last_access: u64,
}

/// A single memory mapping entry used for address lookup.
/// Simplified from MemMapping for faster lookup.
#[derive(Clone)]
struct MappingEntry {
    start: u64,
    end: u64,
    pgoff: u64,
    path: PathBuf,
}

/// Per-process cached memory mappings.
struct ProcessMappings {
    mappings: Vec<MappingEntry>,
}

impl ProcessMappings {
    fn from_mem_mappings(maps: &[MemMapping]) -> Self {
        let mappings = maps
            .iter()
            .filter(|m| {
                // Only keep executable file-backed mappings
                m.is_exec && !m.filename.is_empty() && !m.filename.starts_with('[')
            })
            .map(|m| MappingEntry {
                start: m.addr,
                end: m.addr + m.len,
                pgoff: m.pgoff,
                path: PathBuf::from(&m.filename),
            })
            .collect();
        Self { mappings }
    }

    /// Find the mapping containing the given virtual address.
    fn find(&self, addr: u64) -> Option<&MappingEntry> {
        // Linear scan is fine for typical process map sizes (10-50 entries)
        self.mappings
            .iter()
            .find(|m| addr >= m.start && addr < m.end)
    }
}

/// DWARF-based stack unwinder.
///
/// Maintains caches for ELF .eh_frame data and process memory mappings.
/// Designed to be instantiated once per reader thread and reused across samples.
#[cfg(feature = "ebpf")]
pub struct DwarfUnwinder {
    /// Cache of parsed .eh_frame data, keyed by ELF file path.
    elf_cache: HashMap<PathBuf, EhFrameData>,
    /// Per-process memory mapping cache
    proc_cache: HashMap<u32, ProcessMappings>,
    /// Reusable gimli UnwindContext (avoids allocation per sample).
    /// The type parameter `usize` is the ReaderOffset type for EndianSlice.
    unwind_ctx: UnwindContext<usize>,
    /// Access counter for LRU eviction
    access_counter: u64,
    /// Set of PIDs that have been blacklisted due to errors
    blacklist: HashMap<u32, u64>, // pid -> blacklist timestamp
}

/// Stub implementation when ebpf feature is not enabled.
/// This ensures the code compiles without gimli/object dependencies.
#[cfg(not(feature = "ebpf"))]
pub struct DwarfUnwinder;

#[cfg(not(feature = "ebpf"))]
impl DwarfUnwinder {
    pub fn new() -> Self {
        Self
    }

    pub fn unwind(
        &mut self,
        _pid: u32,
        _dwarf_data: &DwarfSampleData,
        _kernel_callchain: &[u64],
        _kernel_callchain_len: u32,
    ) -> Result<Vec<u64>> {
        bail!("DWARF unwind requires the 'ebpf' feature")
    }

    pub fn is_blacklisted(&self, _pid: u32) -> bool {
        false
    }

    pub fn invalidate_process(&mut self, _pid: u32) {}

    pub fn evict_lru_if_needed(&mut self) {}
}

#[cfg(feature = "ebpf")]
impl DwarfUnwinder {
    /// Create a new DwarfUnwinder with empty caches.
    pub fn new() -> Self {
        Self {
            elf_cache: HashMap::new(),
            proc_cache: HashMap::new(),
            unwind_ctx: UnwindContext::new(),
            access_counter: 0,
            blacklist: HashMap::new(),
        }
    }

    /// Perform DWARF unwind for a single sample.
    ///
    /// Takes the DWARF sample data (registers + stack snapshot) and the kernel
    /// callchain from PERF_SAMPLE_CALLCHAIN. Returns a merged callchain with
    /// kernel frames from FP unwind + user frames from DWARF unwind.
    ///
    /// On any error, returns Err and the caller should fall back to the
    /// kernel-provided FP callchain.
    pub fn unwind(
        &mut self,
        pid: u32,
        dwarf_data: &DwarfSampleData,
        kernel_callchain: &[u64],
        kernel_callchain_len: u32,
    ) -> Result<Vec<u64>> {
        // Check if registers are available (abi != 0)
        if dwarf_data.regs_abi == 0 {
            bail!("no user registers available (kernel-only sample)");
        }

        // Check if stack data is available
        if dwarf_data.stack_data.is_empty() || dwarf_data.stack_dyn_size == 0 {
            bail!("no stack data available");
        }

        // Ensure process mappings are loaded
        self.ensure_mappings_loaded(pid)?;

        // Extract initial register values
        let mut rip = dwarf_data.regs[REG_IDX_RIP];
        let mut rsp = dwarf_data.regs[REG_IDX_RSP];
        let mut rbp = dwarf_data.regs[REG_IDX_RBP];

        // The stack snapshot starts at the RSP value at sample time
        let stack_base = rsp;
        let stack_data = &dwarf_data.stack_data;
        let stack_size = dwarf_data.stack_dyn_size as usize;

        // Perform frame-by-frame DWARF unwind
        let mut user_ips: Vec<u64> = Vec::with_capacity(32);
        user_ips.push(rip); // First frame is the sampled IP

        for _ in 0..MAX_CALLCHAIN_DEPTH {
            // Find the mapping for current PC (borrow proc_cache immutably)
            let mapping = match self.proc_cache.get(&pid).and_then(|m| m.find(rip)) {
                Some(m) => m.clone(),
                None => {
                    break;
                }
            };

            // Ensure .eh_frame is loaded for this ELF file
            if self.ensure_eh_frame_loaded(&mapping.path).is_err() {
                break;
            }

            // Calculate the relative address within the ELF file
            let relative_addr = rip - mapping.start + mapping.pgoff;

            // Try to unwind one frame using DWARF info
            let eh_data = self.elf_cache.get(&mapping.path).unwrap();
            let eh_frame_vaddr = eh_data.eh_frame_vaddr;
            let load_bias = eh_data.load_bias;

            // Calculate the address to look up in .eh_frame FDEs.
            // Convert file offset (relative_addr) to ELF virtual address by adding load_bias.
            // This works uniformly for both ET_DYN (load_bias=0) and ET_EXEC (load_bias=0x400000),
            // and correctly handles extra high-address mmaps of ET_EXEC files (e.g. node/V8).
            let lookup_addr = relative_addr + load_bias;

            // SAFETY: We transmute the lifetime of the eh_frame data slice to 'static.
            // This is safe because:
            // 1. The data lives in self.elf_cache which is not modified during unwind_one_frame
            // 2. The EndianSlice created from this data does not outlive this loop iteration
            let eh_frame_slice: &'static [u8] =
                unsafe { std::mem::transmute::<&[u8], &'static [u8]>(eh_data.data.as_slice()) };

            match Self::unwind_one_frame_static(
                &mut self.unwind_ctx,
                eh_frame_slice,
                eh_frame_vaddr,
                lookup_addr,
                rip,
                rsp,
                rbp,
                stack_base,
                stack_data,
                stack_size,
            ) {
                Ok((new_rip, new_rsp, new_rbp)) => {
                    // Validate the new frame
                    if new_rip == 0 || new_rip == rip {
                        break; // Reached bottom of stack or stuck
                    }
                    if new_rsp <= rsp {
                        break; // Stack should grow downward (RSP increases going up)
                    }
                    rip = new_rip;
                    rsp = new_rsp;
                    rbp = new_rbp;
                    user_ips.push(rip);
                }
                Err(_) => {
                    break;
                }
            }
        }

        // Merge kernel and user callchains
        Ok(merge_callchains(
            kernel_callchain,
            kernel_callchain_len,
            &user_ips,
        ))
    }

    /// Check if a PID is blacklisted.
    pub fn is_blacklisted(&self, pid: u32) -> bool {
        self.blacklist.contains_key(&pid)
    }

    /// Add a PID to the blacklist.
    pub fn blacklist_pid(&mut self, pid: u32) {
        self.blacklist.insert(pid, self.access_counter);
    }

    /// Remove a process from all caches (e.g., on process exit).
    pub fn invalidate_process(&mut self, pid: u32) {
        self.proc_cache.remove(&pid);
        self.blacklist.remove(&pid);
    }

    /// Evict least-recently-used ELF cache entries if over the limit.
    pub fn evict_lru_if_needed(&mut self) {
        if self.elf_cache.len() <= MAX_ELF_CACHE_SIZE {
            return;
        }

        // Find the entry with the smallest last_access
        let target_size = MAX_ELF_CACHE_SIZE * 3 / 4; // Evict down to 75%
        let mut entries: Vec<(PathBuf, u64)> = self
            .elf_cache
            .iter()
            .map(|(k, v)| (k.clone(), v.last_access))
            .collect();
        entries.sort_by_key(|(_, access)| *access);

        let to_remove = self.elf_cache.len() - target_size;
        for (key, _) in entries.into_iter().take(to_remove) {
            self.elf_cache.remove(&key);
        }
    }

    /// Ensure process memory mappings are loaded into cache.
    fn ensure_mappings_loaded(&mut self, pid: u32) -> Result<()> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.proc_cache.entry(pid) {
            let maps = read_proc_maps(pid)?;
            let mappings = ProcessMappings::from_mem_mappings(&maps);
            e.insert(mappings);
        }
        Ok(())
    }

    /// Ensure .eh_frame data is loaded and cached for an ELF file.
    fn ensure_eh_frame_loaded(&mut self, path: &Path) -> Result<()> {
        self.access_counter += 1;
        let counter = self.access_counter;

        if let Some(entry) = self.elf_cache.get_mut(path) {
            entry.last_access = counter;
            return Ok(());
        }

        // Load ELF file and extract .eh_frame
        let file_data = fs::read(path)
            .map_err(|e| anyhow::anyhow!("failed to read ELF {}: {}", path.display(), e))?;

        let obj = object::File::parse(&*file_data)
            .map_err(|e| anyhow::anyhow!("failed to parse ELF {}: {}", path.display(), e))?;

        let eh_frame_section = obj
            .section_by_name(".eh_frame")
            .ok_or_else(|| anyhow::anyhow!("no .eh_frame in {}", path.display()))?;

        let eh_frame_data = eh_frame_section.data().map_err(|e| {
            anyhow::anyhow!("failed to read .eh_frame from {}: {}", path.display(), e)
        })?;

        // Get the .eh_frame section's virtual address for PC-relative decoding
        let eh_frame_vaddr = eh_frame_section.address();

        // Calculate load bias: the difference between the first LOAD segment's
        // virtual address and its file offset. This converts a file offset to
        // an ELF virtual address for FDE lookup.
        // - ET_DYN (PIE/shared lib): typically p_vaddr=0, p_offset=0 → bias=0
        // - ET_EXEC: typically p_vaddr=0x400000, p_offset=0 → bias=0x400000
        use object::ObjectSegment;
        let load_bias = obj
            .segments()
            .filter(|s| {
                // The first PT_LOAD segment always has p_offset=0 and maps the
                // ELF header itself. Its p_vaddr gives us the load base address.
                let (file_offset, file_size) = s.file_range();
                file_offset == 0 && file_size > 0
            })
            .next()
            .map(|s| s.address()) // p_vaddr of the first LOAD (p_offset=0)
            .unwrap_or(0);

        let entry = EhFrameData {
            data: eh_frame_data.to_vec(),
            eh_frame_vaddr,
            load_bias,
            last_access: counter,
        };

        self.elf_cache.insert(path.to_path_buf(), entry);
        self.evict_lru_if_needed();

        Ok(())
    }

    /// Unwind a single frame using DWARF .eh_frame data.
    ///
    /// This is a static method that takes the unwind context and eh_frame data
    /// separately to avoid borrow checker issues with &mut self.
    ///
    /// Returns (new_rip, new_rsp, new_rbp) for the caller frame.
    fn unwind_one_frame_static(
        unwind_ctx: &mut UnwindContext<usize>,
        eh_frame_slice: &'static [u8],
        eh_frame_vaddr: u64,
        relative_addr: u64,
        current_rip: u64,
        current_rsp: u64,
        current_rbp: u64,
        stack_base: u64,
        stack_data: &[u8],
        stack_size: usize,
    ) -> Result<(u64, u64, u64)> {
        let eh_frame = EhFrame::new(eh_frame_slice, LittleEndian);
        // Set the .eh_frame section's virtual address so gimli can decode
        // PC-relative (DW_EH_PE_pcrel) FDE addresses correctly.
        let bases = BaseAddresses::default().set_eh_frame(eh_frame_vaddr);

        // Find the FDE (Frame Description Entry) for this address
        let mut entries = eh_frame.entries(&bases);
        let mut found_fde = None;

        while let Ok(Some(entry)) = entries.next() {
            match entry {
                CieOrFde::Cie(_) => continue,
                CieOrFde::Fde(partial) => {
                    if let Ok(fde) =
                        partial.parse(|_, _, offset| eh_frame.cie_from_offset(&bases, offset))
                        && fde.contains(relative_addr)
                    {
                        found_fde = Some(fde);
                        break;
                    }
                }
            }
        }

        let fde = found_fde
            .ok_or_else(|| anyhow::anyhow!("no FDE found for address 0x{:x}", relative_addr))?;

        // Get unwind info for this specific address
        let row = fde
            .unwind_info_for_address(&eh_frame, &bases, unwind_ctx, relative_addr)
            .map_err(|e| anyhow::anyhow!("unwind_info_for_address failed: {}", e))?;

        // Calculate CFA (Canonical Frame Address)
        let cfa = match row.cfa() {
            gimli::CfaRule::RegisterAndOffset { register, offset } => {
                let reg_val = get_register_value(*register, current_rsp, current_rbp)?;
                (reg_val as i64 + offset) as u64
            }
            gimli::CfaRule::Expression(_) => {
                bail!("CFA expression rules not supported");
            }
        };

        // Recover return address (RIP of caller)
        let new_rip = match row.register(gimli::Register(DWARF_X86_64_RIP)) {
            RegisterRule::Undefined => bail!("return address undefined"),
            RegisterRule::Offset(offset) => {
                let addr = (cfa as i64 + offset) as u64;
                read_stack_u64(addr, stack_base, stack_data, stack_size)?
            }
            RegisterRule::SameValue => current_rip,
            RegisterRule::Register(reg) => get_register_value(reg, current_rsp, current_rbp)?,
            _ => bail!("unsupported return address rule"),
        };

        // Recover RSP (stack pointer of caller) = CFA
        let new_rsp = cfa;

        // Recover RBP
        let new_rbp = match row.register(gimli::Register(DWARF_X86_64_RBP)) {
            RegisterRule::Undefined | RegisterRule::SameValue => current_rbp,
            RegisterRule::Offset(offset) => {
                let addr = (cfa as i64 + offset) as u64;
                read_stack_u64(addr, stack_base, stack_data, stack_size)?
            }
            RegisterRule::Register(reg) => get_register_value(reg, current_rsp, current_rbp)?,
            _ => current_rbp,
        };

        Ok((new_rip, new_rsp, new_rbp))
    }
}

/// Get the value of a DWARF register from current frame state.
#[cfg(feature = "ebpf")]
fn get_register_value(
    register: gimli::Register,
    current_rsp: u64,
    current_rbp: u64,
) -> Result<u64> {
    match register.0 {
        DWARF_X86_64_RSP => Ok(current_rsp),
        DWARF_X86_64_RBP => Ok(current_rbp),
        _ => bail!("unsupported register {} in CFA rule", register.0),
    }
}

/// Read a u64 value from the captured stack snapshot.
///
/// `addr` is the virtual address to read from.
/// `stack_base` is the RSP value at sample time (start of stack snapshot).
/// `stack_data` is the captured stack bytes.
#[cfg(feature = "ebpf")]
fn read_stack_u64(addr: u64, stack_base: u64, stack_data: &[u8], stack_size: usize) -> Result<u64> {
    if addr < stack_base {
        bail!(
            "stack read below base: addr=0x{:x}, base=0x{:x}",
            addr,
            stack_base
        );
    }
    let offset = (addr - stack_base) as usize;
    if offset + 8 > stack_size || offset + 8 > stack_data.len() {
        bail!(
            "stack read out of bounds: offset={}, stack_size={}",
            offset,
            stack_size
        );
    }
    Ok(u64::from_ne_bytes(
        stack_data[offset..offset + 8].try_into().unwrap(),
    ))
}

/// Merge kernel FP callchain with DWARF user-space callchain.
///
/// The kernel callchain from PERF_SAMPLE_CALLCHAIN contains:
///   [PERF_CONTEXT_KERNEL, kernel_ip1, kernel_ip2, ..., PERF_CONTEXT_USER, user_ip1, ...]
///
/// We extract the kernel frames (between PERF_CONTEXT_KERNEL and PERF_CONTEXT_USER)
/// and append the DWARF-unwound user frames.
pub fn merge_callchains(
    kernel_callchain: &[u64],
    kernel_callchain_len: u32,
    user_ips: &[u64],
) -> Vec<u64> {
    let klen = kernel_callchain_len as usize;
    let mut merged = Vec::with_capacity(klen + user_ips.len() + 2);

    // Extract kernel frames from the FP callchain
    let mut in_kernel = false;
    for i in 0..klen {
        let ip = kernel_callchain[i];
        if ip == PERF_CONTEXT_KERNEL {
            in_kernel = true;
            merged.push(ip); // Keep the context marker
            continue;
        }
        if ip == PERF_CONTEXT_USER {
            // End of kernel frames, switch to user frames from DWARF
            break;
        }
        if in_kernel {
            if merged.len() >= MAX_CALLCHAIN_DEPTH {
                break;
            }
            merged.push(ip);
        }
    }

    // Add PERF_CONTEXT_USER marker and DWARF user frames
    if !user_ips.is_empty() && merged.len() < MAX_CALLCHAIN_DEPTH {
        merged.push(PERF_CONTEXT_USER);
        for &ip in user_ips {
            if merged.len() >= MAX_CALLCHAIN_DEPTH {
                break;
            }
            merged.push(ip);
        }
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merge_callchains_kernel_and_user() {
        let kernel_chain = [
            PERF_CONTEXT_KERNEL,
            0xFFFF_8000_0001_0000, // kernel frame 1
            0xFFFF_8000_0002_0000, // kernel frame 2
            PERF_CONTEXT_USER,
            0x0000_7F00_0001_0000, // FP user frame (will be replaced)
        ];
        let user_ips = vec![
            0x0000_7F00_0001_0000, // DWARF user frame 1
            0x0000_7F00_0002_0000, // DWARF user frame 2
            0x0000_7F00_0003_0000, // DWARF user frame 3
        ];

        let merged = merge_callchains(&kernel_chain, 5, &user_ips);

        assert_eq!(merged[0], PERF_CONTEXT_KERNEL);
        assert_eq!(merged[1], 0xFFFF_8000_0001_0000);
        assert_eq!(merged[2], 0xFFFF_8000_0002_0000);
        assert_eq!(merged[3], PERF_CONTEXT_USER);
        assert_eq!(merged[4], 0x0000_7F00_0001_0000);
        assert_eq!(merged[5], 0x0000_7F00_0002_0000);
        assert_eq!(merged[6], 0x0000_7F00_0003_0000);
        assert_eq!(merged.len(), 7);
    }

    #[test]
    fn test_merge_callchains_user_only() {
        // No kernel context markers - just user frames
        let kernel_chain = [0x0000_7F00_0001_0000, 0x0000_7F00_0002_0000];
        let user_ips = vec![
            0x0000_7F00_0001_0000,
            0x0000_7F00_0002_0000,
            0x0000_7F00_0003_0000,
        ];

        let merged = merge_callchains(&kernel_chain, 2, &user_ips);

        // No kernel frames extracted (no PERF_CONTEXT_KERNEL marker)
        // Should just have PERF_CONTEXT_USER + user frames
        assert_eq!(merged[0], PERF_CONTEXT_USER);
        assert_eq!(merged[1], 0x0000_7F00_0001_0000);
        assert_eq!(merged.len(), 4);
    }

    #[test]
    fn test_merge_callchains_empty_user() {
        let kernel_chain = [
            PERF_CONTEXT_KERNEL,
            0xFFFF_8000_0001_0000,
            PERF_CONTEXT_USER,
        ];
        let user_ips: Vec<u64> = vec![];

        let merged = merge_callchains(&kernel_chain, 3, &user_ips);

        // Should have kernel context + kernel frame, no user frames
        assert_eq!(merged[0], PERF_CONTEXT_KERNEL);
        assert_eq!(merged[1], 0xFFFF_8000_0001_0000);
        assert_eq!(merged.len(), 2);
    }

    #[test]
    fn test_mapping_entry_find() {
        let mappings = ProcessMappings {
            mappings: vec![
                MappingEntry {
                    start: 0x400000,
                    end: 0x401000,
                    pgoff: 0,
                    path: PathBuf::from("/usr/bin/test"),
                },
                MappingEntry {
                    start: 0x7F0000000000,
                    end: 0x7F0000021000,
                    pgoff: 0,
                    path: PathBuf::from("/usr/lib/libc.so.6"),
                },
            ],
        };

        assert!(mappings.find(0x400500).is_some());
        assert_eq!(
            mappings.find(0x400500).unwrap().path,
            PathBuf::from("/usr/bin/test")
        );
        assert!(mappings.find(0x7F0000010000).is_some());
        assert!(mappings.find(0x300000).is_none());
        assert!(mappings.find(0x401000).is_none()); // end is exclusive
    }

    #[test]
    fn test_merge_callchains_kernel_only_no_user_marker() {
        // Kernel callchain without PERF_CONTEXT_USER marker
        let kernel_chain = [
            PERF_CONTEXT_KERNEL,
            0xFFFF_8000_0001_0000,
            0xFFFF_8000_0002_0000,
        ];
        let user_ips = vec![0x0000_7F00_0001_0000];

        let merged = merge_callchains(&kernel_chain, 3, &user_ips);

        // All kernel frames should be included (no PERF_CONTEXT_USER to stop)
        assert_eq!(merged[0], PERF_CONTEXT_KERNEL);
        assert_eq!(merged[1], 0xFFFF_8000_0001_0000);
        assert_eq!(merged[2], 0xFFFF_8000_0002_0000);
        assert_eq!(merged[3], PERF_CONTEXT_USER);
        assert_eq!(merged[4], 0x0000_7F00_0001_0000);
        assert_eq!(merged.len(), 5);
    }

    #[test]
    fn test_merge_callchains_empty_both() {
        let kernel_chain: [u64; 0] = [];
        let user_ips: Vec<u64> = vec![];

        let merged = merge_callchains(&kernel_chain, 0, &user_ips);
        assert_eq!(merged.len(), 0);
    }

    #[test]
    fn test_process_mappings_from_mem_mappings() {
        let maps = vec![
            MemMapping {
                addr: 0x400000,
                len: 0x1000,
                pgoff: 0,
                is_exec: true,
                filename: "/usr/bin/test".to_string(),
            },
            // Non-executable mapping should be filtered out
            MemMapping {
                addr: 0x500000,
                len: 0x1000,
                pgoff: 0,
                is_exec: false,
                filename: "/usr/lib/data.so".to_string(),
            },
            // [stack] should be filtered out
            MemMapping {
                addr: 0x7FFF00000000,
                len: 0x10000,
                pgoff: 0,
                is_exec: true,
                filename: "[stack]".to_string(),
            },
        ];

        let proc_maps = ProcessMappings::from_mem_mappings(&maps);
        // Only the executable file-backed mapping should remain
        assert_eq!(proc_maps.mappings.len(), 1);
        assert_eq!(proc_maps.mappings[0].path, PathBuf::from("/usr/bin/test"));
    }

    #[cfg(feature = "ebpf")]
    #[test]
    fn test_dwarf_unwinder_blacklist() {
        let mut unwinder = DwarfUnwinder::new();

        assert!(!unwinder.is_blacklisted(42));
        unwinder.blacklist_pid(42);
        assert!(unwinder.is_blacklisted(42));

        // invalidate_process should remove from blacklist
        unwinder.invalidate_process(42);
        assert!(!unwinder.is_blacklisted(42));
    }

    #[cfg(feature = "ebpf")]
    #[test]
    fn test_dwarf_unwinder_unwind_no_regs() {
        let mut unwinder = DwarfUnwinder::new();
        let dwarf_data = DwarfSampleData {
            regs_abi: 0, // No user registers
            regs: [0u64; DWARF_REGS_COUNT],
            stack_data: vec![0u8; 1024],
            stack_dyn_size: 1024,
        };

        let result = unwinder.unwind(1, &dwarf_data, &[], 0);
        assert!(result.is_err());
    }

    #[cfg(feature = "ebpf")]
    #[test]
    fn test_dwarf_unwinder_unwind_no_stack() {
        let mut unwinder = DwarfUnwinder::new();
        let dwarf_data = DwarfSampleData {
            regs_abi: 1,
            regs: [0x7FFF0000, 0x7FFF1000, 0x400000],
            stack_data: vec![], // No stack data
            stack_dyn_size: 0,
        };

        let result = unwinder.unwind(1, &dwarf_data, &[], 0);
        assert!(result.is_err());
    }

    #[cfg(feature = "ebpf")]
    #[test]
    fn test_read_stack_u64_basic() {
        // Stack base at 0x7FFF0000, data contains known values
        let mut stack = vec![0u8; 64];
        // Write 0xDEADBEEF_CAFEBABE at offset 0
        let val: u64 = 0xDEADBEEF_CAFEBABE;
        stack[0..8].copy_from_slice(&val.to_ne_bytes());
        // Write 0x1234567890ABCDEF at offset 16
        let val2: u64 = 0x1234567890ABCDEF;
        stack[16..24].copy_from_slice(&val2.to_ne_bytes());

        let base = 0x7FFF0000u64;
        assert_eq!(
            read_stack_u64(base, base, &stack, 64).unwrap(),
            0xDEADBEEF_CAFEBABE
        );
        assert_eq!(
            read_stack_u64(base + 16, base, &stack, 64).unwrap(),
            0x1234567890ABCDEF
        );

        // Out of bounds
        assert!(read_stack_u64(base + 60, base, &stack, 64).is_err());
        // Below base
        assert!(read_stack_u64(base - 8, base, &stack, 64).is_err());
    }
}
