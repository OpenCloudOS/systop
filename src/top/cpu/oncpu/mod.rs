// Live eBPF runtime query worker for one CPU.
//
// The CPU overview collector owns this service. A UI command opens a target;
// a worker thread attaches the sched_switch BPF program and samples its
// per-CPU runtime map once per second until another target replaces it or the
// UI closes the view. Collection, recordings and idle CPU screens never load
// or attach BPF.

pub mod engine;
pub mod model;
pub mod procfs;
pub mod view;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use engine::OnCpuEngine;
use procfs::{EbpfSource, ProcMetaResolver};

pub use model::OnCpuSnapshot;

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
struct Target {
    cpu_id: usize,
    generation: u64,
}

#[derive(Default)]
struct Control {
    target: Option<Target>,
    stop: bool,
}

struct Shared {
    control: Mutex<Control>,
    wake: Condvar,
    current_generation: AtomicU64,
    latest: Mutex<Option<Arc<OnCpuSnapshot>>>,
}

impl Shared {
    fn is_active(&self, generation: u64) -> bool {
        self.current_generation.load(Ordering::Acquire) == generation
    }

    fn publish(&self, snapshot: Arc<OnCpuSnapshot>) {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_active(snapshot.generation) {
            *latest = Some(snapshot);
        }
    }
}

/// Sender side used by the CPU collector. All methods are non-blocking; the
/// BPF program is attached and detached on the worker thread.
pub struct OnCpuService {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Default for OnCpuService {
    fn default() -> Self {
        Self::new()
    }
}

impl OnCpuService {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                control: Mutex::new(Control::default()),
                wake: Condvar::new(),
                current_generation: AtomicU64::new(0),
                latest: Mutex::new(None),
            }),
            worker: None,
        }
    }

    pub fn open(&mut self, cpu_id: usize, generation: u64) {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
            && let Some(worker) = self.worker.take()
        {
            let _ = worker.join();
        }

        {
            let mut control = self
                .shared
                .control
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            control.target = Some(Target { cpu_id, generation });
        }
        self.shared
            .current_generation
            .store(generation, Ordering::Release);
        *self.shared.latest.lock().unwrap_or_else(|e| e.into_inner()) = None;

        if self.worker.is_none() {
            let shared = Arc::clone(&self.shared);
            match thread::Builder::new()
                .name("systop-oncpu".into())
                .spawn(move || worker_loop(shared))
            {
                Ok(worker) => self.worker = Some(worker),
                Err(err) => {
                    publish_error(
                        &self.shared,
                        cpu_id,
                        generation,
                        &format!("cannot start query worker: {err}"),
                    );
                    return;
                }
            }
        }
        self.shared.wake.notify_all();
    }

    pub fn close(&mut self) {
        self.shared.current_generation.store(0, Ordering::Release);
        {
            let mut control = self
                .shared
                .control
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            control.target = None;
        }
        *self.shared.latest.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.shared.wake.notify_all();
    }

    pub fn latest(&self) -> Option<Arc<OnCpuSnapshot>> {
        let latest = self.shared.latest.lock().unwrap_or_else(|e| e.into_inner());
        latest
            .as_ref()
            .filter(|snapshot| self.shared.is_active(snapshot.generation))
            .cloned()
    }
}

impl Drop for OnCpuService {
    fn drop(&mut self) {
        self.shared.current_generation.store(0, Ordering::Release);
        {
            let mut control = self
                .shared
                .control
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            control.stop = true;
            control.target = None;
        }
        self.shared.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn publish_error(shared: &Arc<Shared>, cpu_id: usize, generation: u64, error: &str) {
    shared.publish(Arc::new(OnCpuSnapshot {
        cpu_id,
        generation,
        rows: Vec::new(),
        sampled: false,
        total_pct: None,
        tasks_pct: 0.0,
        usr_pct: 0.0,
        sys_pct: 0.0,
        user_pct: 0.0,
        nice_pct: 0.0,
        system_pct: 0.0,
        irq_pct: 0.0,
        softirq_pct: 0.0,
        idle_pct: 0.0,
        iowait_pct: 0.0,
        steal_pct: 0.0,
        error: Some(error.to_string()),
    }));
}

fn worker_loop(shared: Arc<Shared>) {
    loop {
        let target = {
            let mut control = shared.control.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if control.stop {
                    return;
                }
                if let Some(target) = control.target {
                    break target;
                }
                control = shared.wake.wait(control).unwrap_or_else(|e| e.into_inner());
            }
        };
        run_target(&shared, target);
    }
}

fn run_target(shared: &Arc<Shared>, target: Target) {
    let source = match EbpfSource::load(target.cpu_id) {
        Ok(source) => source,
        Err(error) => {
            publish_error(shared, target.cpu_id, target.generation, &error);
            while shared.is_active(target.generation) {
                let deadline = Instant::now() + SAMPLE_INTERVAL;
                wait_until_next_tick(shared, target.generation, deadline);
            }
            return;
        }
    };
    let mut engine = OnCpuEngine::new();
    let mut resolver = ProcMetaResolver::new();

    while shared.is_active(target.generation) {
        match source.sample() {
            Ok(sample) => {
                let metrics = engine.sample(&sample);
                let rows = engine.rows(&metrics.usages, &mut resolver);
                if !shared.is_active(target.generation) {
                    return;
                }
                shared.publish(Arc::new(OnCpuSnapshot {
                    cpu_id: target.cpu_id,
                    generation: target.generation,
                    rows,
                    sampled: true,
                    total_pct: metrics.proc.total_pct,
                    tasks_pct: metrics.tasks_pct,
                    usr_pct: metrics.proc.usr_pct,
                    sys_pct: metrics.proc.sys_pct,
                    user_pct: metrics.proc.user_pct,
                    nice_pct: metrics.proc.nice_pct,
                    system_pct: metrics.proc.system_pct,
                    irq_pct: metrics.proc.irq_pct,
                    softirq_pct: metrics.proc.softirq_pct,
                    idle_pct: metrics.proc.idle_pct,
                    iowait_pct: metrics.proc.iowait_pct,
                    steal_pct: metrics.proc.steal_pct,
                    error: None,
                }));
            }
            Err(error) => publish_error(shared, target.cpu_id, target.generation, &error),
        }
        let deadline = Instant::now() + SAMPLE_INTERVAL;
        wait_until_next_tick(shared, target.generation, deadline);
    }
}

fn wait_until_next_tick(shared: &Arc<Shared>, generation: u64, deadline: Instant) {
    let mut control = shared.control.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if control.stop || !shared.is_active(generation) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let (guard, _) = shared
            .wake
            .wait_timeout(control, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        control = guard;
    }
}

#[cfg(test)]
mod live_bpf_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn pinned_cpu() -> usize {
        let mut set = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
        let rc =
            unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
        assert_eq!(rc, 0, "cannot read affinity");
        (0..libc::CPU_SETSIZE as usize)
            .find(|cpu| unsafe { libc::CPU_ISSET(*cpu, &set) })
            .expect("no CPU available")
    }

    /// End-to-end reconciliation: keep one CPU busy, then compare the BPF
    /// task-runtime sum with /proc/stat busy over the same sampling window.
    /// Requires root/CAP_BPF and a kernel that allows tracepoint attachment.
    #[test]
    #[ignore = "requires CAP_BPF/root and sched_switch tracepoint permission"]
    fn bpf_task_sum_matches_proc_stat_busy_on_a_busy_cpu() {
        let cpu = pinned_cpu();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let mut set = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
            unsafe {
                libc::CPU_ZERO(&mut set);
                libc::CPU_SET(cpu, &mut set);
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set);
            }
            let mut value = 0u64;
            while !worker_stop.load(Ordering::Relaxed) {
                value = std::hint::black_box(value.wrapping_add(1));
            }
        });

        let source = EbpfSource::load(cpu).expect("cannot load/attach oncpu_runtime BPF");
        let mut engine = OnCpuEngine::new();
        let baseline = source.sample().expect("cannot read BPF baseline");
        assert_eq!(engine.sample(&baseline).proc.total_pct, None);

        // Two seconds reduces jiffy quantization noise.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            std::hint::black_box(0u64);
        }
        let sample = source.sample().expect("cannot read BPF sample");
        let metrics = engine.sample(&sample);
        stop.store(true, Ordering::Relaxed);
        let _ = worker.join();

        let total = metrics.proc.total_pct.expect("no /proc/stat delta");
        let unexplained =
            total - metrics.tasks_pct - metrics.proc.iowait_pct - metrics.proc.steal_pct;
        println!(
            "cpu={cpu} TOTAL={total:.2}% TASKS={:.2}% USR={:.2}% SYS={:.2}% IOWAIT={:.2}% STEAL={:.2}% UNEXPLAINED={unexplained:.2}%",
            metrics.tasks_pct,
            metrics.proc.usr_pct,
            metrics.proc.sys_pct,
            metrics.proc.iowait_pct,
            metrics.proc.steal_pct
        );
        assert!(
            unexplained.abs() <= 10.0,
            "BPF task sum plus iowait/steal differs from /proc/stat busy by {unexplained:.2}%"
        );
    }
}
