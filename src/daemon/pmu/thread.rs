// NUMA topology detection for Per-NUMA PMU pipeline
//
// Detects NUMA node → CPU mapping from sysfs, providing the
// foundation for NUMA-aware thread binding and memory allocation.

use std::ffi::CString;
use std::io;

use anyhow::Result;

use crate::collector::sysfs::detect_numa_cpu_mapping;

/// Default stack size for NUMA-bound threads.
///
/// 128 KiB was chosen empirically: a `stack_high_water_mark` probe
/// across a full PMU run shows the three thread bodies
/// (`ring_thread_main`, `task_thread_main`, `dict_thread_main`) all
/// peaking around 5–13 KiB of live stack (iterative loops, all
/// large data on the heap). 128 KiB leaves ~10× headroom for:
///   - AVX-512 signal frames (~2.5 KiB with full ZMM state),
///   - Rust panic unwind + `backtrace-rs` symbolication (~20 KiB),
///   - TLS destructor chains on thread exit.
///
/// Relative to the glibc default of 2 MiB, this cuts pre-faulted
/// stack RSS by 94 % (210 threads × 1.875 MiB saved ≈ 394 MB).
///
/// The `NumaStack` allocator pre-faults every page under `MPOL_BIND`
/// to guarantee stack pages are NUMA-local, so `stack_size` is also
/// the exact RSS cost — there is no lazy-fault savings to be had by
/// over-provisioning.
///
/// See `stack_high_water_mark()` for the runtime probe that reports
/// observed peak usage; re-tune this constant upward if a thread
/// body grows a large on-stack allocation.
pub const DEFAULT_STACK_SIZE: usize = 128 * 1024;

/// Magic pattern written to every stack byte at allocation time. The
/// `stack_high_water_mark()` probe scans upward from the guard page
/// looking for the first byte that has been overwritten (i.e. stops
/// matching this pattern) — that offset is the peak stack depth.
/// Chosen to be a recognisable 8-byte sequence unlikely to appear
/// accidentally in saved registers / spill slots.
const STACK_FILL_MAGIC: u8 = 0xA5;

/// Return the guard size and total mapping size for a page-aligned stack.
fn stack_mapping_layout(stack_size: usize, raw_page_size: libc::c_long) -> Result<(usize, usize)> {
    let page_size = usize::try_from(raw_page_size)
        .map_err(|_| anyhow::anyhow!("invalid system page size: {}", raw_page_size))?;
    anyhow::ensure!(
        page_size.is_power_of_two(),
        "invalid system page size: {}",
        raw_page_size
    );
    anyhow::ensure!(stack_size > 0, "NUMA stack size must be nonzero");
    let usable_size = stack_size
        .checked_add(page_size - 1)
        .map(|size| size & !(page_size - 1))
        .ok_or_else(|| anyhow::anyhow!("NUMA stack size alignment overflow"))?;
    let total_size = usable_size
        .checked_add(page_size)
        .ok_or_else(|| anyhow::anyhow!("NUMA stack mapping size overflow"))?;
    anyhow::ensure!(
        total_size <= isize::MAX as usize,
        "NUMA stack mapping exceeds the addressable object size"
    );
    Ok((page_size, total_size))
}

/// NUMA node → CPU mapping
#[derive(Debug, Clone)]
pub struct NumaNode {
    /// NUMA node ID
    pub node_id: usize,
    /// Online CPU IDs belonging to this node
    pub cpus: Vec<u32>,
}

/// Full NUMA topology of the system
#[derive(Debug, Clone)]
pub struct NumaTopology {
    /// Per-node information, sorted by node_id
    pub nodes: Vec<NumaNode>,
}

impl NumaTopology {
    /// Detect NUMA topology from sysfs.
    ///
    /// Reads /sys/devices/system/node/nodeN/cpulist to build
    /// the NUMA node → CPU mapping. Falls back to a single
    /// pseudo-node containing all online CPUs if sysfs is unavailable.
    pub fn detect() -> Result<Self> {
        let mapping = detect_numa_cpu_mapping()?;
        let nodes: Vec<NumaNode> = mapping
            .into_iter()
            .map(|(node_id, cpus)| NumaNode { node_id, cpus })
            .collect();
        Ok(Self { nodes })
    }

    /// Total number of NUMA nodes with online CPUs
    pub fn num_nodes(&self) -> usize {
        self.nodes.len()
    }

    /// Filter to only include the specified online CPUs.
    /// This intersects each node's CPU list with the given set.
    pub fn filter_cpus(&self, online_cpus: &[u32]) -> Self {
        let online_set: std::collections::HashSet<u32> = online_cpus.iter().copied().collect();
        let nodes: Vec<NumaNode> = self
            .nodes
            .iter()
            .map(|node| {
                let cpus: Vec<u32> = node
                    .cpus
                    .iter()
                    .copied()
                    .filter(|c| online_set.contains(c))
                    .collect();
                NumaNode {
                    node_id: node.node_id,
                    cpus,
                }
            })
            .filter(|node| !node.cpus.is_empty())
            .collect();
        Self { nodes }
    }
}

// ---------------------------------------------------------------------------
// NUMA-aware stack allocation and thread creation (Plan B)
// ---------------------------------------------------------------------------

/// A stack allocated via `mmap` and bound to a specific NUMA node via `mbind`.
///
/// The layout is: `[guard page (PROT_NONE)] [usable stack ...]`
/// Total allocation = one system page (guard) + page-aligned usable stack.
///
/// On `Drop`, the entire region is `munmap`-ed.
struct NumaStack {
    /// Base address of the mmap region (including guard page).
    base: *mut u8,
    /// Total mmap size (guard + usable stack).
    total_size: usize,
    /// Runtime system page size reserved for the guard.
    guard_size: usize,
}

// Safety: the mmap region is exclusively owned and only used by one thread.
unsafe impl Send for NumaStack {}

impl NumaStack {
    /// Map the stack and guard without faulting in usable pages.
    fn alloc_mapping(stack_size: usize) -> Result<Self> {
        let raw_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let (guard_size, total_size) = stack_mapping_layout(stack_size, raw_page_size)?;

        // Step 1: mmap
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                total_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            anyhow::bail!(
                "mmap({} bytes) for NUMA stack failed: {}",
                total_size,
                io::Error::last_os_error()
            );
        }
        let stack = Self {
            base: base as *mut u8,
            total_size,
            guard_size,
        };

        // Step 2: guard page at the bottom; Drop releases the mapping on error.
        let ret = unsafe { libc::mprotect(base, guard_size, libc::PROT_NONE) };
        if ret != 0 {
            anyhow::bail!("mprotect guard page failed: {}", io::Error::last_os_error());
        }
        Ok(stack)
    }

    /// Allocate a NUMA-bound stack.
    ///
    /// 1. Map the page-aligned usable stack plus one system guard page.
    /// 2. Protect the entire guard page with `PROT_NONE`.
    /// 3. `mbind(MPOL_BIND, nodemask)` to bind physical pages to `numa_node`.
    /// 4. `madvise(MADV_HUGEPAGE)` on the usable region to opt-in to THP.
    /// 5. Pre-fault every usable page under the mbind policy.
    fn alloc(stack_size: usize, numa_node: usize) -> Result<Self> {
        let stack = Self::alloc_mapping(stack_size)?;

        // Step 3: mbind to target NUMA node
        let nodemask: u64 = 1u64 << numa_node;
        let maxnode = std::mem::size_of::<u64>() * 8 + 1;
        let ret = unsafe {
            libc::syscall(
                libc::SYS_mbind,
                stack.base as *mut libc::c_void,
                stack.total_size,
                2i32, // MPOL_BIND
                &nodemask as *const u64,
                maxnode,
                0u32, // flags
            )
        };
        if ret != 0 {
            anyhow::bail!(
                "mbind(MPOL_BIND, node={}) for stack failed: {}",
                numa_node,
                io::Error::last_os_error()
            );
        }
        stack.initialize_usable();
        Ok(stack)
    }

    /// Apply the hugepage hint and pre-fault only the usable stack region.
    fn initialize_usable(&self) {
        // Step 4: opt-in to Transparent Huge Pages (THP) for the usable
        // region. For an 8 MiB Reader stack, 2 MiB pages collapse 2048
        // dTLB entries into 4, substantially reducing iTLB/dTLB misses on
        // the hot path (stack unwind buffers, callchain temporaries, etc.).
        //
        // This is a best-effort hint:
        //   - If madvise fails, log at debug and continue with base pages.
        //   - The guard page is intentionally excluded: it must remain a
        //     system-sized PROT_NONE page, separate from usable hugepages.
        //   - Placed AFTER mbind so any physical pages the kernel later
        //     collapses (via khugepaged) still respect MPOL_BIND.
        //   - Placed BEFORE pre-fault so the write-fault loop below has a
        //     chance to land directly on hugepages.
        //
        // THP only applies to MAP_ANONYMOUS | MAP_PRIVATE mappings on all
        // supported kernels, which matches our mmap flags above.
        let usable_base = self.stack_ptr();
        let stack_size = self.stack_size();
        let ret = unsafe { libc::madvise(usable_base, stack_size, libc::MADV_HUGEPAGE) };
        if ret != 0 {
            log::debug!(
                "madvise(MADV_HUGEPAGE) for NUMA stack (size={}) failed: {} \
                 (continuing with {}-byte base pages)",
                stack_size,
                io::Error::last_os_error(),
                self.guard_size,
            );
        }

        // Step 5: pre-fault usable pages (skip guard page) so physical pages
        // are allocated under the mbind policy we just set.
        //
        // We write `STACK_FILL_MAGIC` instead of 0 so that the
        // `stack_high_water_mark()` probe can later tell which pages
        // the thread actually touched (any byte != magic = touched).
        // The write triggers the fault exactly like a 0 write would,
        // so the NUMA-binding guarantee is unchanged.
        unsafe {
            std::ptr::write_bytes(usable_base as *mut u8, STACK_FILL_MAGIC, stack_size);
        }
    }

    /// Pointer to the usable stack region (after guard page).
    fn stack_ptr(&self) -> *mut libc::c_void {
        unsafe { self.base.add(self.guard_size) as *mut libc::c_void }
    }

    /// Size of the usable stack region (excluding guard page).
    fn stack_size(&self) -> usize {
        self.total_size - self.guard_size
    }

    /// Observed peak stack depth, in bytes.
    ///
    /// x86_64 pthread stacks grow **downward** — i.e. the thread's
    /// first SP is at the high address and moves toward the low
    /// (guard-page-adjacent) end. `NumaStack::alloc` filled every
    /// byte with `STACK_FILL_MAGIC` at creation time; any byte the
    /// thread actually wrote through its SP now holds a different
    /// value.
    ///
    /// To compute the high-water mark we scan **upward from the guard
    /// page** and find the first byte that no longer matches the
    /// magic pattern. Everything **above** that byte has been touched
    /// by the thread (or by the kernel's iret frame on signal
    /// delivery). The returned depth is
    /// `stack_size - offset_of_first_touched_byte`.
    ///
    /// MUST only be called after the thread has exited
    /// (post-`pthread_join`) — concurrent stack writes would race
    /// with the scan.
    ///
    /// Cost: a single linear sweep of the usable stack bytes on
    /// shutdown. For a 512 KiB stack this is ~100 μs; for the full
    /// daemon with ~216 threads that is ~20 ms total, amortised over
    /// the whole shutdown path.
    pub fn stack_high_water_mark(&self) -> usize {
        let size = self.stack_size();
        if size == 0 {
            return 0;
        }
        // Safety: NumaStack owns the whole region; this is only
        // called after the thread has joined, so no concurrent writes
        // can occur.
        let bytes: &[u8] =
            unsafe { std::slice::from_raw_parts(self.stack_ptr() as *const u8, size) };
        // Scan from the low (guard-adjacent) end upward; the first
        // non-magic byte delimits the untouched → touched boundary.
        // `memchr`-style byte scan is auto-vectorised by the compiler
        // — a single pass over 512 KiB costs ~100 μs on typical
        // hardware and only runs at shutdown.
        for (i, &b) in bytes.iter().enumerate() {
            if b != STACK_FILL_MAGIC {
                return size - i;
            }
        }
        0
    }
}

impl Drop for NumaStack {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base as *mut libc::c_void, self.total_size);
        }
    }
}

/// Handle to a thread created with [`spawn_on_cpus`].
///
/// Owns the NUMA-bound stack memory. When [`join()`](ThreadHandle::join) is
/// called, the thread is joined via `pthread_join` and the stack is released
/// via `munmap` (through `NumaStack::drop`).
pub struct ThreadHandle<T> {
    pthread: libc::pthread_t,
    stack: Option<NumaStack>,
    result_rx: Option<std::sync::mpsc::Receiver<T>>,
    /// Thread name — preserved for inclusion in the stack
    /// high-water-mark log emitted on `join()`.
    name: String,
}

// Safety: pthread_t is a plain integer/pointer; the stack is exclusively owned.
unsafe impl<T: Send> Send for ThreadHandle<T> {}

impl<T> ThreadHandle<T> {
    /// Wait for the thread to finish and return its result.
    ///
    /// After joining, the NUMA-bound stack is automatically freed.
    /// The stack's observed high-water mark (peak depth in bytes) is
    /// logged at `info` level so you can verify that `DEFAULT_STACK_SIZE`
    /// has sensible headroom — re-tune the constant when the worst
    /// observed usage approaches the configured size.
    pub fn join(mut self) -> Result<T> {
        let mut retval: *mut libc::c_void = std::ptr::null_mut();
        let ret = unsafe { libc::pthread_join(self.pthread, &mut retval) };
        if ret != 0 {
            anyhow::bail!("pthread_join failed: {}", io::Error::from_raw_os_error(ret));
        }
        // Mark as joined so Drop won't call pthread_join again.
        // The stack is moved out and will be freed when this function returns.
        let stack = self.stack.take();
        if let Some(ref st) = stack {
            let peak = st.stack_high_water_mark();
            let size = st.stack_size();
            let pct = if size > 0 { peak * 100 / size } else { 0 };
            log::info!(
                "[stack-probe] thread '{}' peak={} bytes ({:.1} KiB) of {} KiB ({}%)",
                self.name,
                peak,
                peak as f64 / 1024.0,
                size / 1024,
                pct,
            );
        }
        drop(stack);
        // Retrieve the result sent by the trampoline.
        let rx = self.result_rx.take().expect("result_rx already consumed");
        rx.recv()
            .map_err(|e| anyhow::anyhow!("thread result channel closed: {}", e))
    }
}

impl<T> Drop for ThreadHandle<T> {
    fn drop(&mut self) {
        // If join() was not called, we must still join to avoid resource leak.
        // The stack cannot be freed while the thread is running.
        if self.stack.is_some() {
            let mut retval: *mut libc::c_void = std::ptr::null_mut();
            unsafe {
                libc::pthread_join(self.pthread, &mut retval);
            }
        }
    }
}

/// Trampoline context passed to `pthread_create`.
/// Uses type-erased `Box<dyn FnOnce()>` to avoid generic type parameters
/// in the extern "C" trampoline function.
struct TrampolineCtx {
    func: Box<dyn FnOnce() + Send>,
    cpus: Vec<u32>,
    name: CString,
}

/// Extern "C" trampoline for `pthread_create`.
///
/// Executes in this order:
/// 1. `pthread_setaffinity_np` — bind CPU (first instruction)
/// 2. `pthread_setname_np` — set thread name
/// 3. Run the user closure
extern "C" fn thread_trampoline(arg: *mut libc::c_void) -> *mut libc::c_void {
    let ctx = unsafe { Box::from_raw(arg as *mut TrampolineCtx) };

    // Step 1 (first instruction): set CPU affinity
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &cpu in &ctx.cpus {
            libc::CPU_SET(cpu as usize, &mut set);
        }
        let ret = libc::pthread_setaffinity_np(
            libc::pthread_self(),
            std::mem::size_of::<libc::cpu_set_t>(),
            &set,
        );
        if ret != 0 {
            log::error!(
                "pthread_setaffinity_np failed for thread {:?}: {}",
                ctx.name,
                io::Error::from_raw_os_error(ret)
            );
        }
    }

    // Step 2: set thread name (Linux limits to 15 chars + NUL)
    unsafe {
        let ret = libc::pthread_setname_np(libc::pthread_self(), ctx.name.as_ptr());
        if ret != 0 {
            log::error!(
                "pthread_setname_np failed for thread {:?}: {}",
                ctx.name,
                io::Error::from_raw_os_error(ret)
            );
        }
    }

    // Step 3: run the user closure
    (ctx.func)();

    std::ptr::null_mut()
}

/// Spawn a thread with a NUMA-bound custom stack.
///
/// The thread's stack is allocated via `mmap` + `mbind` on the target NUMA
/// node **before** `pthread_create`, guaranteeing that stack memory is 100%
/// local. CPU affinity is set as the very first instruction in the new thread
/// via `pthread_setaffinity_np`.
///
/// Returns a [`ThreadHandle`] that must be joined to reclaim the stack memory.
///
/// # Arguments
/// * `name`       – Thread name (for `/proc/self/task/*/comm`).
/// * `cpus`       – CPU IDs to bind the thread to.
/// * `numa_node`  – NUMA node ID for stack memory placement.
/// * `stack_size` – Usable stack size in bytes (default: [`DEFAULT_STACK_SIZE`]).
/// * `f`          – Closure to execute on the new thread.
pub fn spawn_on_cpus<F, T>(
    name: &str,
    cpus: &[u32],
    numa_node: usize,
    stack_size: usize,
    f: F,
) -> Result<ThreadHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    if cpus.is_empty() {
        anyhow::bail!("spawn_on_cpus: CPU list is empty");
    }

    // 1. Allocate NUMA-bound stack
    let stack = NumaStack::alloc(stack_size, numa_node)?;

    log::debug!(
        "Allocated NUMA stack for thread '{}': addr={:#x}..{:#x} size={} node={}",
        name,
        stack.stack_ptr() as usize,
        stack.stack_ptr() as usize + stack.stack_size(),
        stack.stack_size(),
        numa_node,
    );

    // 2. Set up pthread attributes with custom stack
    let mut attr: libc::pthread_attr_t = unsafe { std::mem::zeroed() };

    let ret = unsafe { libc::pthread_attr_init(&mut attr) };
    if ret != 0 {
        anyhow::bail!(
            "pthread_attr_init failed: {}",
            io::Error::from_raw_os_error(ret)
        );
    }
    // From here on, we must destroy attr on all exit paths.

    let ret =
        unsafe { libc::pthread_attr_setstack(&mut attr, stack.stack_ptr(), stack.stack_size()) };
    if ret != 0 {
        unsafe {
            libc::pthread_attr_destroy(&mut attr);
        }
        anyhow::bail!(
            "pthread_attr_setstack failed: {}",
            io::Error::from_raw_os_error(ret)
        );
    }

    let ret =
        unsafe { libc::pthread_attr_setdetachstate(&mut attr, libc::PTHREAD_CREATE_JOINABLE) };
    if ret != 0 {
        unsafe {
            libc::pthread_attr_destroy(&mut attr);
        }
        anyhow::bail!(
            "pthread_attr_setdetachstate failed: {}",
            io::Error::from_raw_os_error(ret)
        );
    }

    // 3. Prepare trampoline context with a channel for the result.
    //    The closure is wrapped in Box<dyn FnOnce()> for type erasure so
    //    the extern "C" trampoline doesn't need generic parameters.
    let (tx, rx) = std::sync::mpsc::channel();

    // Linux pthread_setname_np() limits thread names to 15 chars (excluding NUL).
    // Callers are expected to stay within this limit; truncate as a safety net.
    const THREAD_NAME_MAX: usize = 15;
    let effective_name: &str = if name.len() > THREAD_NAME_MAX {
        &name[..THREAD_NAME_MAX]
    } else {
        name
    };

    let c_name = CString::new(effective_name).unwrap_or_else(|_| CString::new("?").unwrap());
    let cpus_vec = cpus.to_vec();

    let wrapped: Box<dyn FnOnce() + Send> = Box::new(move || {
        let result = f();
        let _ = tx.send(result);
    });

    let ctx = Box::new(TrampolineCtx {
        func: wrapped,
        cpus: cpus_vec,
        name: c_name,
    });
    let ctx_ptr = Box::into_raw(ctx) as *mut libc::c_void;

    // 4. Create the thread
    let mut pthread: libc::pthread_t = unsafe { std::mem::zeroed() };
    let ret = unsafe { libc::pthread_create(&mut pthread, &attr, thread_trampoline, ctx_ptr) };

    unsafe {
        libc::pthread_attr_destroy(&mut attr);
    }

    if ret != 0 {
        // Reclaim the context to avoid leak
        unsafe {
            drop(Box::from_raw(ctx_ptr as *mut TrampolineCtx));
        }
        anyhow::bail!(
            "pthread_create failed for '{}': {}",
            name,
            io::Error::from_raw_os_error(ret)
        );
    }

    Ok(ThreadHandle {
        pthread,
        stack: Some(stack),
        result_rx: Some(rx),
        name: effective_name.to_string(),
    })
}

// ---------------------------------------------------------------------------
// Standalone helpers (for use inside thread entry points or benchmarks)
// ---------------------------------------------------------------------------

/// Set the calling thread's memory allocation policy to `MPOL_BIND` for the
/// given NUMA node. All subsequent heap allocations will be satisfied from
/// that node's local memory.
///
/// This is **non-fatal**: on failure a warning is logged but `Ok(())` is
/// returned, because first-touch on a correctly-affinitized thread is usually
/// sufficient.
pub fn set_numa_mempolicy(node_id: usize) -> Result<()> {
    let nodemask: u64 = 1u64 << node_id;
    let maxnode = std::mem::size_of::<u64>() * 8 + 1;
    let ret = unsafe {
        libc::syscall(
            libc::SYS_set_mempolicy,
            2i32, // MPOL_BIND
            &nodemask as *const u64,
            maxnode,
        )
    };
    if ret != 0 {
        log::warn!(
            "set_mempolicy(MPOL_BIND, node={}) failed: {}",
            node_id,
            io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Set the calling thread's CPU affinity to the given set of CPUs.
///
/// This is a thin wrapper around `sched_setaffinity` for use in benchmarks
/// and other contexts that don't need a custom NUMA-bound stack.
pub fn set_cpu_affinity(cpus: &[u32]) -> Result<()> {
    if cpus.is_empty() {
        anyhow::bail!("set_cpu_affinity: CPU list is empty");
    }
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        for &cpu in cpus {
            libc::CPU_SET(cpu as usize, &mut set);
        }
        let ret = libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
        if ret != 0 {
            anyhow::bail!("sched_setaffinity failed: {}", io::Error::last_os_error());
        }
    }
    log::info!(
        "CPU affinity set to {:?}{}",
        &cpus[..cpus.len().min(8)],
        if cpus.len() > 8 { "..." } else { "" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stack_mapping_layout_4k_and_64k() {
        for page_size in [4096usize, 65536] {
            for (requested, usable) in [
                (1, page_size),
                (page_size - 1, page_size),
                (page_size, page_size),
                (page_size + 1, 2 * page_size),
                (DEFAULT_STACK_SIZE, DEFAULT_STACK_SIZE),
                (DEFAULT_STACK_SIZE + 1, DEFAULT_STACK_SIZE + page_size),
            ] {
                assert_eq!(
                    stack_mapping_layout(requested, page_size as libc::c_long).unwrap(),
                    (page_size, usable + page_size)
                );
            }
        }
    }

    #[test]
    fn test_stack_mapping_layout_rejects_invalid_sizes() {
        for page_size in [-1, 0, 3, 4095, 65535] {
            assert!(stack_mapping_layout(DEFAULT_STACK_SIZE, page_size).is_err());
        }
        assert!(stack_mapping_layout(0, 4096).is_err());
        assert!(stack_mapping_layout(0, 65536).is_err());
    }

    #[test]
    fn test_stack_mapping_layout_rejects_overflow() {
        for page_size in [4096usize, 65536] {
            let raw_page_size = page_size as libc::c_long;
            assert!(stack_mapping_layout(usize::MAX, raw_page_size).is_err());
            assert!(stack_mapping_layout(usize::MAX - page_size + 1, raw_page_size).is_err());
            let largest_total = (isize::MAX as usize) & !(page_size - 1);
            let largest_usable = largest_total - page_size;
            assert_eq!(
                stack_mapping_layout(largest_usable, raw_page_size).unwrap(),
                (page_size, largest_total)
            );
            assert!(stack_mapping_layout(largest_usable + 1, raw_page_size).is_err());
        }
    }

    #[test]
    fn test_stack_mapping_host_guard_and_usable_region() {
        // Exercise the real mapping path without requiring mbind permissions.
        let stack = NumaStack::alloc_mapping(DEFAULT_STACK_SIZE + 1).unwrap();
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        assert_eq!(stack.guard_size, page_size);
        assert_eq!(stack.base as usize % page_size, 0);
        assert_eq!(stack.stack_ptr() as usize % page_size, 0);
        assert_eq!(stack.stack_ptr() as usize, stack.base as usize + page_size);
        assert_eq!(stack.stack_size() % page_size, 0);
        assert!(stack.stack_size() > DEFAULT_STACK_SIZE);
        assert!(stack.stack_size() - (DEFAULT_STACK_SIZE + 1) < page_size);
        assert_eq!(stack.total_size, stack.stack_size() + page_size);

        fn permissions_at(maps: &str, address: usize) -> &str {
            maps.lines()
                .find_map(|line| {
                    let mut fields = line.split_whitespace();
                    let (start, end) = fields.next()?.split_once('-')?;
                    let start = usize::from_str_radix(start, 16).ok()?;
                    let end = usize::from_str_radix(end, 16).ok()?;
                    let permissions = fields.next()?;
                    (start <= address && address < end).then_some(permissions)
                })
                .expect("stack address missing from /proc/self/maps")
        }

        // Check permissions before any writes; never access the guard itself.
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        assert_eq!(permissions_at(&maps, stack.base as usize), "---p");
        assert_eq!(
            permissions_at(&maps, stack.stack_ptr() as usize - 1),
            "---p"
        );
        for offset in (0..stack.stack_size()).step_by(page_size) {
            assert_eq!(
                permissions_at(&maps, stack.stack_ptr() as usize + offset),
                "rw-p"
            );
        }
        assert_eq!(
            permissions_at(&maps, stack.base as usize + stack.total_size - 1),
            "rw-p"
        );

        stack.initialize_usable();
        assert_eq!(stack.stack_high_water_mark(), 0);
        let usable = stack.stack_ptr() as *mut u8;
        unsafe {
            usable.add(stack.stack_size() - 1).write(0);
        }
        assert_eq!(stack.stack_high_water_mark(), 1);
        unsafe {
            usable.write(0);
        }
        assert_eq!(stack.stack_high_water_mark(), stack.stack_size());
    }

    #[test]
    fn test_stack_mapping_host_pthread_attributes() {
        let stack = NumaStack::alloc_mapping(DEFAULT_STACK_SIZE + 1).unwrap();
        let mut attr: libc::pthread_attr_t = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::pthread_attr_init(&mut attr) }, 0);
        let set_result = unsafe {
            libc::pthread_attr_setstack(&mut attr, stack.stack_ptr(), stack.stack_size())
        };
        let mut address = std::ptr::null_mut();
        let mut size = 0;
        let get_result = unsafe { libc::pthread_attr_getstack(&attr, &mut address, &mut size) };
        let destroy_result = unsafe { libc::pthread_attr_destroy(&mut attr) };
        assert_eq!(set_result, 0);
        assert_eq!(get_result, 0);
        assert_eq!(destroy_result, 0);
        assert_eq!(address, stack.stack_ptr());
        assert_eq!(size, stack.stack_size());
    }

    #[test]
    fn test_detect_topology() {
        // Should not fail even on non-NUMA systems
        let topo = NumaTopology::detect().unwrap();
        assert!(!topo.nodes.is_empty());
        for node in &topo.nodes {
            assert!(!node.cpus.is_empty());
        }
    }
}
