// BPF loader utilities for trigger subsystem — aya-based implementation
//
// Uses the `aya` crate for BPF program loading, map management, tracepoint
// attachment, and ring buffer consumption. Replaces ~800 lines of raw
// bpf() syscall + ELF parsing code with aya's type-safe API.
#[cfg(feature = "ebpf")]
pub(crate) mod inner {
    use anyhow::{Context, Result};
    use aya::EbpfLoader;
    use aya::maps::{Array, MapData, RingBuf};
    use aya::programs::TracePoint;
    use std::collections::HashMap;
    use std::os::unix::io::{AsRawFd, RawFd};

    /// A tracepoint attachment specification.
    #[derive(Debug, Clone)]
    pub struct TracepointSpec {
        /// BPF program name in the ELF (e.g. "handle_wakeup")
        pub prog_name: String,
        /// Tracepoint category (e.g. "sched")
        pub category: String,
        /// Tracepoint name (e.g. "sched_wakeup")
        pub tp_name: String,
    }

    /// A loaded and attached BPF trigger program, owning all aya resources.
    pub struct LoadedTriggerProg {
        /// The aya Ebpf object (owns program fds, map fds, links)
        ebpf: aya::Ebpf,
        ring_bufs: HashMap<String, RingBuf<MapData>>,
    }

    impl LoadedTriggerProg {
        /// Load a BPF ELF object, set global variables, and attach tracepoints.        ///
        /// # Arguments
        /// * `elf_bytes` - Pre-compiled BPF ELF object bytes
        /// * `globals` - Global variable patches: (name, value_bytes)
        /// * `tracepoints` - Tracepoint programs to attach
        pub fn load(
            elf_bytes: &[u8],
            globals: &[(&str, &[u8])],
            tracepoints: &[TracepointSpec],
        ) -> Result<Self> {
            // Bump RLIMIT_MEMLOCK (needed on kernels < 5.11 without memcg accounting)
            let rlim = libc::rlimit {
                rlim_cur: libc::RLIM_INFINITY,
                rlim_max: libc::RLIM_INFINITY,
            };
            unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };

            // Build loader with global variable patches, then load
            let mut loader = EbpfLoader::new();
            for &(name, value) in globals {
                loader.override_global(name, value, true);
            }
            let mut ebpf = loader
                .load(elf_bytes)
                .context("failed to load BPF ELF via aya")?;

            // Load and attach each tracepoint program
            for spec in tracepoints {
                let prog: &mut TracePoint = ebpf
                    .program_mut(&spec.prog_name)
                    .ok_or_else(|| {
                        anyhow::anyhow!("BPF program '{}' not found in ELF", spec.prog_name)
                    })?
                    .try_into()
                    .context("program is not a TracePoint")?;

                prog.load()
                    .with_context(|| format!("failed to load BPF program '{}'", spec.prog_name))?;

                prog.attach(&spec.category, &spec.tp_name)
                    .with_context(|| {
                        format!(
                            "failed to attach '{}' to tracepoint {}/{}",
                            spec.prog_name, spec.category, spec.tp_name
                        )
                    })?;

                log::info!(
                    "Attached BPF program '{}' to tracepoint {}/{}",
                    spec.prog_name,
                    spec.category,
                    spec.tp_name
                );
            }

            Ok(Self {
                ebpf,
                ring_bufs: HashMap::new(),
            })
        }

        fn ring_buf_mut(&mut self, map_name: &str) -> Option<&mut RingBuf<MapData>> {
            if !self.ring_bufs.contains_key(map_name) {
                let Some(map) = self.ebpf.take_map(map_name) else {
                    log::warn!("ring buffer map '{}' not found", map_name);
                    return None;
                };
                let ring_buf = match RingBuf::try_from(map) {
                    Ok(rb) => rb,
                    Err(e) => {
                        log::warn!("failed to create RingBuf from map '{}': {:#}", map_name, e);
                        return None;
                    }
                };
                self.ring_bufs.insert(map_name.to_string(), ring_buf);
            }
            self.ring_bufs.get_mut(map_name)
        }

        pub fn ring_buf_fd(&mut self, map_name: &str) -> Option<RawFd> {
            self.ring_buf_mut(map_name).map(|rb| rb.as_raw_fd())
        }

        /// Seed an ARRAY map: write each `(index, value)` pair.
        ///
        /// Used to publish filter tables (e.g. which syscall ids to track)
        /// before the programs start reporting.
        pub fn fill_array_u8(&mut self, map_name: &str, entries: &[(u32, u8)]) -> Result<()> {
            let Some(map) = self.ebpf.take_map(map_name) else {
                anyhow::bail!("array map '{}' not found", map_name)
            };
            let mut arr: Array<MapData, u8> = Array::try_from(map)
                .with_context(|| format!("map '{}' is not an ARRAY", map_name))?;
            for &(idx, val) in entries {
                arr.set(idx, val, 0)
                    .with_context(|| format!("failed to set '{}'[{}] = {}", map_name, idx, val))?;
            }
            Ok(())
        }

        /// Drain all pending events from the named ring buffer map.
        ///
        /// Returns raw event byte vectors. The caller is responsible for
        /// parsing them into the appropriate event struct.
        pub fn drain_ring_buf(&mut self, map_name: &str) -> Vec<Vec<u8>> {
            let mut events = Vec::new();

            let Some(ring_buf) = self.ring_buf_mut(map_name) else {
                return events;
            };

            // Drain all available items
            while let Some(item) = ring_buf.next() {
                let data: &[u8] = &item;
                events.push(data.to_vec());
            }

            events
        }
    }
}

// ============================================================================
// Stub implementation when ebpf feature is disabled
// ============================================================================

#[cfg(not(feature = "ebpf"))]
pub(crate) mod inner {
    use std::os::unix::io::RawFd;

    #[derive(Debug, Clone)]
    pub struct TracepointSpec {
        pub prog_name: String,
        pub category: String,
        pub tp_name: String,
    }

    pub struct LoadedTriggerProg;

    impl LoadedTriggerProg {
        pub fn load(
            _elf_bytes: &[u8],
            _globals: &[(&str, &[u8])],
            _tracepoints: &[TracepointSpec],
        ) -> anyhow::Result<Self> {
            anyhow::bail!("eBPF support disabled at compile time")
        }

        pub fn drain_ring_buf(&mut self, _map_name: &str) -> Vec<Vec<u8>> {
            Vec::new()
        }

        pub fn fill_array_u8(
            &mut self,
            _map_name: &str,
            _entries: &[(u32, u8)],
        ) -> anyhow::Result<()> {
            anyhow::bail!("eBPF support disabled at compile time")
        }

        pub fn ring_buf_fd(&mut self, _map_name: &str) -> Option<RawFd> {
            None
        }
    }
}
