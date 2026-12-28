// eBPF runtime source and procfs metadata resolver for the CPU drill-down.
//
// The BPF program is attached only while the oncpu page is open. It accounts
// exact per-CPU runtime in nanoseconds; procfs is used only to resolve the
// TIDs reported by BPF into process-level display metadata.

use super::model::{MetaResolver, RuntimeSample, TaskMeta};

#[cfg(feature = "ebpf")]
mod ebpf_impl {
    use super::*;
    use crate::top::cpu::oncpu::model::ProcTicks;
    use aya::maps::{MapData, PerCpuArray, PerCpuHashMap};
    use aya::programs::TracePoint;
    use aya::{Ebpf, EbpfLoader, Pod};
    use std::collections::HashMap;
    use std::fs;

    use crate::collector::procfs::{parse_proc_stat_content, uid_to_username};

    macro_rules! aligned_bpf {
        ($path:literal) => {{
            #[repr(C, align(8))]
            struct AlignedObj {
                data: [u8; include_bytes!($path).len()],
            }
            static OBJ: AlignedObj = AlignedObj {
                data: *include_bytes!($path),
            };
            &OBJ.data as &'static [u8]
        }};
    }

    const ONCPU_OBJ: &[u8] = aligned_bpf!("../../../../bpf/oncpu_runtime.bpf.o");

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CpuState {
        tid: u32,
        _pad: u32,
        started_ns: u64,
    }
    unsafe impl Pod for CpuState {}

    fn bump_memlock() {
        let rlim = libc::rlimit {
            rlim_cur: libc::RLIM_INFINITY,
            rlim_max: libc::RLIM_INFINITY,
        };
        unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };
    }

    fn monotonic_ns() -> u64 {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } == 0 {
            ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
        } else {
            0
        }
    }

    pub struct EbpfSource {
        ebpf: Ebpf,
        cpu_id: usize,
    }

    impl EbpfSource {
        pub fn load(cpu_id: usize) -> Result<Self, String> {
            bump_memlock();
            let mut ebpf = EbpfLoader::new()
                .load(ONCPU_OBJ)
                .map_err(|e| format!("failed to load oncpu_runtime BPF: {e:#}"))?;
            let prog: &mut TracePoint = ebpf
                .program_mut("handle_switch")
                .ok_or_else(|| "BPF program handle_switch missing".to_string())?
                .try_into()
                .map_err(|e| format!("handle_switch is not a tracepoint: {e}"))?;
            prog.load()
                .map_err(|e| format!("failed to load handle_switch: {e:#}"))?;
            prog.attach("sched", "sched_switch")
                .map_err(|e| format!("failed to attach sched/sched_switch: {e:#}"))?;
            Ok(Self { ebpf, cpu_id })
        }

        pub fn sample(&self) -> Result<RuntimeSample, String> {
            let runtime_map = self
                .ebpf
                .map("runtime")
                .ok_or_else(|| "BPF map runtime missing".to_string())?;
            let runtime = PerCpuHashMap::<&MapData, u32, u64>::try_from(runtime_map)
                .map_err(|e| format!("cannot read runtime map: {e}"))?;
            let mut cumulative = HashMap::new();
            for entry in runtime.iter() {
                let (tid, values) = entry.map_err(|e| format!("runtime map iteration: {e}"))?;
                cumulative.insert(tid, values.get(self.cpu_id).copied().unwrap_or(0));
            }

            let state_map = self
                .ebpf
                .map("running")
                .ok_or_else(|| "BPF map running missing".to_string())?;
            let states = PerCpuArray::<&MapData, CpuState>::try_from(state_map)
                .map_err(|e| format!("cannot read running map: {e}"))?;
            let per_cpu = states
                .get(&0u32, 0)
                .map_err(|e| format!("cannot read per-CPU state: {e}"))?;
            let state = per_cpu.get(self.cpu_id).copied().unwrap_or(CpuState {
                tid: 0,
                _pad: 0,
                started_ns: 0,
            });

            Ok(RuntimeSample {
                cumulative,
                current_tid: state.tid,
                current_started_ns: state.started_ns,
                now_ns: monotonic_ns(),
                proc_ticks: cpu_ticks(self.cpu_id),
            })
        }
    }

    /// Cumulative `/proc/stat` jiffies for one CPU.
    /// Guest counters are already folded into user/nice by the kernel.
    fn cpu_ticks(cpu_id: usize) -> Option<ProcTicks> {
        let content = fs::read_to_string("/proc/stat").ok()?;
        let prefix = format!("cpu{cpu_id} ");
        let line = content
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))?;
        let mut fields = line
            .split_whitespace()
            .filter_map(|v| v.parse::<u64>().ok());
        let user = fields.next()?;
        let nice = fields.next()?;
        let system = fields.next()?;
        let idle = fields.next()?;
        let iowait = fields.next().unwrap_or(0);
        let irq = fields.next().unwrap_or(0);
        let softirq = fields.next().unwrap_or(0);
        let steal = fields.next().unwrap_or(0);
        Some(ProcTicks {
            user,
            nice,
            system,
            idle,
            iowait,
            irq,
            softirq,
            steal,
        })
    }

    pub struct ProcMetaResolver {
        cache: HashMap<u32, TaskMeta>,
        users: HashMap<u32, String>,
    }

    impl Default for ProcMetaResolver {
        fn default() -> Self {
            Self::new()
        }
    }

    impl ProcMetaResolver {
        pub fn new() -> Self {
            Self {
                cache: HashMap::new(),
                users: HashMap::new(),
            }
        }

        fn user(&mut self, uid: u32) -> String {
            self.users
                .entry(uid)
                .or_insert_with(|| uid_to_username(uid))
                .clone()
        }
    }

    impl MetaResolver for ProcMetaResolver {
        fn resolve(&mut self, tid: u32) -> Option<TaskMeta> {
            let status = match fs::read_to_string(format!("/proc/{tid}/status")) {
                Ok(status) => status,
                Err(_) => {
                    // A short-lived task may have exited after running on the
                    // CPU. Keep its runtime visible instead of dropping it.
                    return Some(TaskMeta {
                        tgid: tid,
                        ppid: 0,
                        starttime: 0,
                        user: "-".into(),
                        command: "(exited)".into(),
                        state: '?',
                        nice: 0,
                        total_threads: 1,
                    });
                }
            };
            let tgid = field(&status, "Tgid:")?.parse::<u32>().ok()?;
            let ppid = field(&status, "PPid:")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            let uid = field(&status, "Uid:")
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);
            let threads = field(&status, "Threads:")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(1);
            let user = self.user(uid);

            let leader_stat = fs::read(format!("/proc/{tgid}/stat"))
                .ok()
                .and_then(|bytes| parse_proc_stat_content(&bytes));
            if let (Some(stat), Some(cached)) = (leader_stat.as_ref(), self.cache.get(&tgid))
                && cached.starttime == stat.starttime
            {
                return Some(cached.clone());
            }
            let task_stat = fs::read(format!("/proc/{tid}/stat"))
                .ok()
                .and_then(|bytes| parse_proc_stat_content(&bytes));
            let stat = leader_stat.as_ref().or(task_stat.as_ref());
            let meta = TaskMeta {
                tgid,
                ppid,
                starttime: stat.map(|s| s.starttime).unwrap_or(0),
                user,
                command: stat.map(|s| s.comm.clone()).unwrap_or_else(|| "?".into()),
                state: stat.map(|s| s.state).unwrap_or('?'),
                nice: stat.map(|s| s.nice).unwrap_or(0),
                total_threads: leader_stat
                    .as_ref()
                    .map(|s| s.num_threads)
                    .unwrap_or(threads),
            };
            self.cache.insert(tgid, meta.clone());
            Some(meta)
        }
    }

    fn field<'a>(status: &'a str, key: &str) -> Option<&'a str> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key).map(str::trim))
    }
}

#[cfg(feature = "ebpf")]
pub use ebpf_impl::{EbpfSource, ProcMetaResolver};

#[cfg(not(feature = "ebpf"))]
mod stub {
    use super::*;

    pub struct EbpfSource;

    impl EbpfSource {
        pub fn load(_cpu_id: usize) -> Result<Self, String> {
            Err("systop was built without the eBPF feature".into())
        }

        pub fn sample(&self) -> Result<RuntimeSample, String> {
            Err("systop was built without the eBPF feature".into())
        }
    }

    #[derive(Default)]
    pub struct ProcMetaResolver;

    impl ProcMetaResolver {
        pub fn new() -> Self {
            Self
        }
    }

    impl MetaResolver for ProcMetaResolver {
        fn resolve(&mut self, _tid: u32) -> Option<TaskMeta> {
            None
        }
    }
}

#[cfg(not(feature = "ebpf"))]
pub use stub::{EbpfSource, ProcMetaResolver};
