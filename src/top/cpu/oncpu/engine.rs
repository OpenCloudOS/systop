// Delta accounting and process grouping for the per-CPU eBPF runtime map.
//
// BPF emits cumulative per-TID, per-CPU nanoseconds at switch-out. User space
// also adds the not-yet-accounted slice of the currently running TID, so the
// delta between two samples is the exact wall time spent on that CPU.

use std::collections::HashMap;

use super::model::*;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TidUsage {
    pub tid: u32,
    pub cpu_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ProcMetrics {
    /// `/proc/stat` busy percentage (100 - idle).
    pub total_pct: Option<f64>,
    /// user + nice.
    pub usr_pct: f64,
    /// system + irq + softirq.
    pub sys_pct: f64,
    pub user_pct: f64,
    pub nice_pct: f64,
    pub system_pct: f64,
    pub irq_pct: f64,
    pub softirq_pct: f64,
    pub idle_pct: f64,
    pub iowait_pct: f64,
    pub steal_pct: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SampleMetrics {
    pub usages: Vec<TidUsage>,
    pub proc: ProcMetrics,
    /// Sum of BPF-attributed task CPU%, equal to the sum of row CPU%.
    pub tasks_pct: f64,
}

pub struct OnCpuEngine {
    prev_live: HashMap<u32, u64>,
    prev_now_ns: Option<u64>,
    prev_ticks: Option<ProcTicks>,
}

impl Default for OnCpuEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl OnCpuEngine {
    pub fn new() -> Self {
        Self {
            prev_live: HashMap::new(),
            prev_now_ns: None,
            prev_ticks: None,
        }
    }

    /// Consume one map sample and return TID usage plus reconciliation metrics.
    /// The first sample only establishes a baseline.
    pub fn sample(&mut self, sample: &RuntimeSample) -> SampleMetrics {
        let live = live_cumulative(sample);
        let metrics = self.proc_metrics(sample.proc_ticks);
        let Some(prev_now) = self.prev_now_ns else {
            self.prev_live = live;
            self.prev_now_ns = Some(sample.now_ns);
            self.prev_ticks = sample.proc_ticks;
            return SampleMetrics {
                usages: Vec::new(),
                proc: ProcMetrics {
                    total_pct: None,
                    ..metrics
                },
                tasks_pct: 0.0,
            };
        };
        if sample.now_ns <= prev_now {
            self.prev_live = live;
            self.prev_now_ns = Some(sample.now_ns);
            self.prev_ticks = sample.proc_ticks;
            return SampleMetrics {
                usages: Vec::new(),
                proc: metrics,
                tasks_pct: 0.0,
            };
        }
        let interval_ns = sample.now_ns - prev_now;
        let mut usages = Vec::new();
        for (&tid, &now_cumulative) in &live {
            let prev = self.prev_live.get(&tid).copied().unwrap_or(0);
            let delta = now_cumulative.saturating_sub(prev);
            if delta > 0 {
                usages.push(TidUsage {
                    tid,
                    cpu_pct: delta as f64 * 100.0 / interval_ns as f64,
                });
            }
        }
        let tasks_pct = usages.iter().map(|usage| usage.cpu_pct).sum();
        self.prev_live = live;
        self.prev_now_ns = Some(sample.now_ns);
        self.prev_ticks = sample.proc_ticks;
        SampleMetrics {
            usages,
            proc: metrics,
            tasks_pct,
        }
    }

    /// `/proc/stat` state ratios over the same sample interval. The
    /// denominator is the sum of all jiffies, so iowait and steal are included
    /// in `total_pct` even though no task runs during them.
    fn proc_metrics(&self, ticks: Option<ProcTicks>) -> ProcMetrics {
        let Some((now, prev)) = ticks.zip(self.prev_ticks) else {
            return ProcMetrics::default();
        };
        let total_delta = now.total().saturating_sub(prev.total());
        if total_delta == 0 {
            return ProcMetrics::default();
        }
        let pct = |current: u64, previous: u64| {
            current.saturating_sub(previous) as f64 * 100.0 / total_delta as f64
        };
        let delta = |field: fn(&ProcTicks) -> u64| pct(field(&now), field(&prev));
        ProcMetrics {
            total_pct: Some(delta(|t| t.total() - t.idle)),
            usr_pct: delta(|t| t.user + t.nice),
            sys_pct: delta(|t| t.system + t.irq + t.softirq),
            user_pct: delta(|t| t.user),
            nice_pct: delta(|t| t.nice),
            system_pct: delta(|t| t.system),
            irq_pct: delta(|t| t.irq),
            softirq_pct: delta(|t| t.softirq),
            idle_pct: delta(|t| t.idle),
            iowait_pct: delta(|t| t.iowait),
            steal_pct: delta(|t| t.steal),
        }
    }

    /// Group TID usage into process rows using procfs metadata.
    pub fn rows(&self, usages: &[TidUsage], resolver: &mut dyn MetaResolver) -> Vec<OnCpuProcess> {
        struct Group {
            running_threads: usize,
            cpu_pct: f64,
            meta: TaskMeta,
        }
        let mut groups: HashMap<(u32, u64), Group> = HashMap::new();
        for usage in usages {
            let Some(meta) = resolver.resolve(usage.tid) else {
                continue;
            };
            let group = groups
                .entry((meta.tgid, meta.starttime))
                .or_insert_with(|| Group {
                    running_threads: 0,
                    cpu_pct: 0.0,
                    meta: meta.clone(),
                });
            group.running_threads += 1;
            group.cpu_pct += usage.cpu_pct;
        }
        let mut rows: Vec<OnCpuProcess> = groups
            .into_values()
            .map(|group| OnCpuProcess {
                tgid: group.meta.tgid,
                ppid: group.meta.ppid,
                starttime: group.meta.starttime,
                user: group.meta.user,
                command: group.meta.command,
                state: group.meta.state,
                nice: group.meta.nice,
                running_threads: group.running_threads,
                total_threads: group.meta.total_threads.max(group.running_threads as u32),
                cpu_pct: group.cpu_pct,
            })
            .collect();
        rows.sort_by(|a, b| {
            b.cpu_pct
                .total_cmp(&a.cpu_pct)
                .then_with(|| a.tgid.cmp(&b.tgid))
        });
        rows
    }
}

fn live_cumulative(sample: &RuntimeSample) -> HashMap<u32, u64> {
    let mut live = sample.cumulative.clone();
    if sample.current_tid != 0 && sample.now_ns > sample.current_started_ns {
        *live.entry(sample.current_tid).or_default() += sample.now_ns - sample.current_started_ns;
    }
    live
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeResolver {
        meta: HashMap<u32, TaskMeta>,
    }

    impl MetaResolver for FakeResolver {
        fn resolve(&mut self, tid: u32) -> Option<TaskMeta> {
            self.meta.get(&tid).cloned()
        }
    }

    fn meta(tgid: u32) -> TaskMeta {
        TaskMeta {
            tgid,
            ppid: 7,
            starttime: 100,
            user: "alice".into(),
            command: format!("proc-{tgid}"),
            state: 'R',
            nice: -2,
            total_threads: 4,
        }
    }

    fn sample(now_ns: u64, cumulative: &[(u32, u64)]) -> RuntimeSample {
        RuntimeSample {
            cumulative: cumulative.iter().copied().collect(),
            current_tid: 0,
            current_started_ns: 0,
            now_ns,
            proc_ticks: None,
        }
    }

    #[test]
    fn first_sample_establishes_baseline_then_deltas_are_exact() {
        let mut engine = OnCpuEngine::new();
        assert!(
            engine
                .sample(&sample(1_000_000_000, &[(100, 100_000_000)]))
                .usages
                .is_empty()
        );
        let usages = engine
            .sample(&sample(2_000_000_000, &[(100, 350_000_000)]))
            .usages;
        assert_eq!(
            usages,
            vec![TidUsage {
                tid: 100,
                cpu_pct: 25.0
            }]
        );
    }

    #[test]
    fn current_running_task_is_included_without_a_switch_out() {
        let mut engine = OnCpuEngine::new();
        assert!(engine.sample(&sample(1_000_000_000, &[])).usages.is_empty());
        let now = 2_000_000_000;
        let usages = engine
            .sample(&RuntimeSample {
                cumulative: HashMap::new(),
                current_tid: 100,
                current_started_ns: 1_500_000_000,
                now_ns: now,
                proc_ticks: None,
            })
            .usages;
        assert_eq!(usages[0].tid, 100);
        assert!((usages[0].cpu_pct - 50.0).abs() < 0.001);
    }

    #[test]
    fn counter_reset_does_not_produce_a_negative_delta() {
        let mut engine = OnCpuEngine::new();
        engine.sample(&sample(1_000_000_000, &[(100, 900_000_000)]));
        let usages = engine
            .sample(&sample(2_000_000_000, &[(100, 10_000_000)]))
            .usages;
        assert!(usages.is_empty());
    }

    #[test]
    fn task_sum_equals_proc_stat_total_without_non_task_time() {
        let mut engine = OnCpuEngine::new();
        // 100 jiffies of elapsed CPU time, 40 idle, and 600 ms of BPF task
        // runtime over a 1 s interval: both metrics must report 60%.
        let first = RuntimeSample {
            now_ns: 1_000_000_000,
            proc_ticks: Some(ProcTicks {
                idle: 600,
                user: 300,
                system: 100,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(engine.sample(&first).proc.total_pct, None);
        let second = RuntimeSample {
            cumulative: [(100, 600_000_000)].into_iter().collect(),
            now_ns: 2_000_000_000,
            proc_ticks: Some(ProcTicks {
                idle: 640,
                user: 330,
                system: 130,
                ..Default::default()
            }),
            ..Default::default()
        };
        let metrics = engine.sample(&second);
        assert!((metrics.proc.total_pct.unwrap() - 60.0).abs() < 0.001);
        assert!((metrics.tasks_pct - 60.0).abs() < 0.001);
        assert!((metrics.proc.total_pct.unwrap() - metrics.tasks_pct).abs() < 0.001);
        assert!((metrics.proc.usr_pct - 30.0).abs() < 0.001);
        assert!((metrics.proc.sys_pct - 30.0).abs() < 0.001);
    }

    #[test]
    fn proc_stat_total_and_task_total_are_reported_separately() {
        let mut engine = OnCpuEngine::new();
        let first = RuntimeSample {
            cumulative: HashMap::new(),
            now_ns: 1_000_000_000,
            proc_ticks: Some(ProcTicks {
                idle: 600,
                user: 300,
                system: 100,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(engine.sample(&first).proc.total_pct, None);
        let second = RuntimeSample {
            cumulative: [(100, 250_000_000)].into_iter().collect(),
            now_ns: 2_000_000_000,
            proc_ticks: Some(ProcTicks {
                idle: 640,
                user: 330,
                system: 130,
                ..Default::default()
            }),
            ..Default::default()
        };
        let metrics = engine.sample(&second);
        // busy = (100 - 40) / 100 = 60%, while BPF task runtime is 25%.
        assert!((metrics.proc.total_pct.unwrap() - 60.0).abs() < 0.001);
        assert!((metrics.tasks_pct - 25.0).abs() < 0.001);
    }

    #[test]
    #[ignore = "release-mode microbenchmark"]
    fn aggregation_microbenchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        for entries in [1_024usize, 16_384] {
            let cumulative: HashMap<u32, u64> = (0..entries)
                .map(|i| (i as u32, 1_000_000 + i as u64 * 1_000))
                .collect();
            let mut sample = RuntimeSample {
                cumulative: cumulative.clone(),
                now_ns: 1_000_000_000,
                ..Default::default()
            };
            let mut resolver = FakeResolver {
                meta: (0..entries)
                    .map(|i| (i as u32, meta((i / 4) as u32)))
                    .collect(),
            };
            let mut engine = OnCpuEngine::new();
            black_box(engine.sample(&sample));
            let iterations = 1_000u32;
            let started = Instant::now();
            for _ in 0..iterations {
                sample.now_ns += 1_000_000_000;
                for value in sample.cumulative.values_mut() {
                    *value += 1_000_000;
                }
                let metrics = engine.sample(&sample);
                black_box(engine.rows(&metrics.usages, &mut resolver));
            }
            let elapsed = started.elapsed();
            println!(
                "entries={entries} iterations={iterations} avg_sample_and_group={:?} total={:?}",
                elapsed / iterations,
                elapsed
            );
        }
    }

    #[test]
    fn tids_of_one_process_are_grouped_and_sorted() {
        let mut resolver = FakeResolver {
            meta: [(100, meta(10)), (101, meta(10)), (200, meta(20))]
                .into_iter()
                .collect(),
        };
        let usages = vec![
            TidUsage {
                tid: 100,
                cpu_pct: 20.0,
            },
            TidUsage {
                tid: 101,
                cpu_pct: 30.0,
            },
            TidUsage {
                tid: 200,
                cpu_pct: 80.0,
            },
        ];
        let rows = OnCpuEngine::new().rows(&usages, &mut resolver);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tgid, 20);
        assert_eq!(rows[0].ppid, 7);
        assert_eq!(rows[1].tgid, 10);
        assert_eq!(rows[1].running_threads, 2);
        assert!((rows[1].cpu_pct - 50.0).abs() < 0.001);
    }
}
