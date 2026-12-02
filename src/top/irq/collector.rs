// IRQ monitoring - data collector
//
// Reuses the existing stats module for data reading,
// wraps it in a MonitorModule-compatible interface.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::stats::{
    AffinityCache, IrqStats, SoftIrqStats, calculate_delta, calculate_softirq_delta,
    read_interrupts, read_soft_interrupts,
};

/// IRQ collector - wraps existing stats functions
/// IRQ render data (snapshot slice for IrqView).
pub struct IrqData {
    pub deltas: Vec<(String, u64)>,
    pub per_cpu_deltas: HashMap<String, Vec<u64>>,
    pub affinity_map: HashMap<String, String>,
    pub effective_affinity_map: HashMap<String, String>,
    pub irq_data: HashMap<String, IrqStats>,
}

/// SoftIRQ render data (snapshot slice for SoftIrqView).
pub struct SoftIrqData {
    pub deltas: Vec<(String, u64)>,
    pub per_cpu_deltas: HashMap<String, Vec<u64>>,
    pub softirq_data: HashMap<String, SoftIrqStats>,
}

/// IRQ module snapshot: both IRQ and SoftIRQ data (collector gathers both).
pub struct IrqSnapshot {
    pub irq: IrqData,
    pub softirq: SoftIrqData,
}

/// Affinity maps are essentially static; re-read them at most this often.
const AFFINITY_TTL: Duration = Duration::from_secs(30);

pub struct IrqCollector {
    pub irq_data: HashMap<String, IrqStats>,
    pub prev_irq_data: HashMap<String, IrqStats>,
    pub deltas: Vec<(String, u64)>,
    pub per_cpu_deltas: HashMap<String, Vec<u64>>,
    pub affinity_map: HashMap<String, String>,
    pub effective_affinity_map: HashMap<String, String>,
    pub last_update: Instant,
    pub cpu_filter: Option<Vec<usize>>,
    /// TTL-cached affinity maps (2 file reads per IRQ directory per refresh).
    affinity: AffinityCache,
}

impl IrqCollector {
    pub fn new(cpu_filter: Option<Vec<usize>>) -> Self {
        Self {
            irq_data: HashMap::new(),
            prev_irq_data: HashMap::new(),
            deltas: Vec::new(),
            per_cpu_deltas: HashMap::new(),
            affinity_map: HashMap::new(),
            effective_affinity_map: HashMap::new(),
            last_update: Instant::now(),
            cpu_filter,
            affinity: AffinityCache::new(AFFINITY_TTL),
        }
    }

    pub fn collect(&mut self) -> anyhow::Result<()> {
        let new_data = read_interrupts()?;
        let new_deltas = calculate_delta(&self.irq_data, &new_data, self.cpu_filter.as_deref());

        // Per-CPU deltas (vs the previous reading, which `irq_data` still holds)
        self.per_cpu_deltas.clear();
        self.per_cpu_deltas.reserve(new_data.len());
        for (irq, new_stats) in &new_data {
            if let Some(old_stats) = self.irq_data.get(irq) {
                let deltas: Vec<u64> = new_stats
                    .counts
                    .iter()
                    .zip(old_stats.counts.iter())
                    .map(|(n, o)| n.saturating_sub(*o))
                    .collect();
                self.per_cpu_deltas.insert(irq.clone(), deltas);
            } else {
                self.per_cpu_deltas
                    .insert(irq.clone(), new_stats.counts.clone());
            }
        }

        // Hand the previous snapshot over without cloning it: on a 320-CPU
        // host that is ~500 IRQs × 320 counters copied every tick.
        self.prev_irq_data = std::mem::replace(&mut self.irq_data, new_data);
        self.deltas = new_deltas;

        // Affinity only changes on IRQ rebalance; keep a TTL cache and copy
        // into the snapshot only when it was actually refreshed.
        if self.affinity.refresh_if_stale() {
            self.affinity_map = self.affinity.smp().clone();
            self.effective_affinity_map = self.affinity.effective().clone();
        }
        self.last_update = Instant::now();

        Ok(())
    }
}

/// SoftIRQ collector
pub struct SoftIrqCollector {
    pub softirq_data: HashMap<String, SoftIrqStats>,
    pub prev_softirq_data: HashMap<String, SoftIrqStats>,
    pub deltas: Vec<(String, u64)>,
    pub per_cpu_deltas: HashMap<String, Vec<u64>>,
    pub last_update: Instant,
    pub cpu_filter: Option<Vec<usize>>,
}

impl SoftIrqCollector {
    pub fn new(cpu_filter: Option<Vec<usize>>) -> Self {
        Self {
            softirq_data: HashMap::new(),
            prev_softirq_data: HashMap::new(),
            deltas: Vec::new(),
            per_cpu_deltas: HashMap::new(),
            last_update: Instant::now(),
            cpu_filter,
        }
    }

    pub fn collect(&mut self) -> anyhow::Result<()> {
        let new_data = read_soft_interrupts()?;
        let new_deltas =
            calculate_softirq_delta(&self.softirq_data, &new_data, self.cpu_filter.as_deref());

        self.per_cpu_deltas.clear();
        for (softirq, new_stats) in &new_data {
            if let Some(old_stats) = self.prev_softirq_data.get(softirq) {
                let deltas: Vec<u64> = new_stats
                    .counts
                    .iter()
                    .zip(old_stats.counts.iter())
                    .map(|(n, o)| n.saturating_sub(*o))
                    .collect();
                self.per_cpu_deltas.insert(softirq.clone(), deltas);
            } else {
                self.per_cpu_deltas
                    .insert(softirq.clone(), new_stats.counts.clone());
            }
        }

        self.prev_softirq_data = new_data.clone();
        self.softirq_data = new_data;
        self.deltas = new_deltas;
        self.last_update = Instant::now();

        Ok(())
    }
}
