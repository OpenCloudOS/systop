// IRQ monitoring module (hardware interrupts + embedded SoftIRQ).
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `IrqModule` is a `ModuleAdapter` alias. `new()` starts in
// IRQ view; `new_softirq()` starts in SoftIRQ view.

pub mod background;
pub mod collector;
pub mod stats;
pub mod view;

use std::sync::mpsc;

use crate::collector::sysfs::parse_cpu_set;
use crate::framework::MonitorModule;
use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{IrqCollectorBg, IrqViewBg};

top_facade!(
    IrqModule,
    IrqCollectorBg,
    IrqViewBg,
    (tx, rx),
    (
        IrqCollectorBg::new(None),
        IrqViewBg::new(tx, false, None),
        rx
    )
);

/// Construct an IRQ module starting in IRQ view.
pub fn new(cpu_filter: Option<Vec<usize>>) -> IrqModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = IrqCollectorBg::new(cpu_filter.clone());
    let view = IrqViewBg::new(cmd_tx, false, cpu_filter);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Construct an IRQ module starting in SoftIRQ view.
pub fn new_softirq(cpu_filter: Option<Vec<usize>>) -> IrqModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = IrqCollectorBg::new(cpu_filter.clone());
    let view = IrqViewBg::new(cmd_tx, true, cpu_filter);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop irq` subcommand.
pub fn run(interval: u64, softirq: bool, cpu: Option<String>) -> anyhow::Result<()> {
    let cpu_filter = match cpu {
        Some(ref s) => Some(parse_cpu_set(s)?),
        None => None,
    };

    let title = if softirq {
        "systop - SoftIRQ Monitor"
    } else {
        "systop - IRQ Monitor"
    };

    let module: Box<dyn MonitorModule> = if softirq {
        Box::new(new_softirq(cpu_filter))
    } else {
        Box::new(new(cpu_filter))
    };

    run_module(module, title, interval)
}
