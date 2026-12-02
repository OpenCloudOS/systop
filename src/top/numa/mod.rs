// NUMA monitoring module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `NumaModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod collector;
pub mod view;

use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{NumaCollectorBg, NumaViewBg};

top_facade!(
    NumaModule,
    NumaCollectorBg,
    NumaViewBg,
    (tx, rx),
    (NumaCollectorBg::new(), NumaViewBg::new(tx), rx)
);

/// Construct a NUMA module with a custom top-N and per-process scan interval.
pub fn with_top_n(top_n: usize, proc_interval: u32) -> NumaModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let mut collector = NumaCollectorBg::with_top_n(top_n);
    collector.set_proc_interval(proc_interval);
    let view = NumaViewBg::new(cmd_tx);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop numa` subcommand.
pub fn run(tick: u64, top_n: usize, proc_interval: u32) -> anyhow::Result<()> {
    run_module(
        with_top_n(top_n, proc_interval),
        "systop - NUMA Monitor",
        tick,
    )
}
