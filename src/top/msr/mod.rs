// CPU MSR / PMC monitoring module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `MsrModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod collector;
pub mod platform;
pub mod view;

use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{MsrCollectorBg, MsrViewBg};

top_facade!(
    MsrModule,
    MsrCollectorBg,
    MsrViewBg,
    (tx, rx),
    (MsrCollectorBg::new(), MsrViewBg::new(tx), rx)
);

/// Construct an MSR module (standalone `systop msr`, daemon, replay, home).
pub fn new() -> MsrModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = MsrCollectorBg::new();
    let view = MsrViewBg::new(cmd_tx);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop msr` subcommand.
pub fn run(tick: u64) -> anyhow::Result<()> {
    run_module(new(), "systop - CPU Performance Counters", tick)
}
