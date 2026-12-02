// cgroup / container monitoring module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `CgModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod collector;
pub mod detect;
pub mod view;

use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{CgCollectorBg, CgViewBg};

top_facade!(
    CgModule,
    CgCollectorBg,
    CgViewBg,
    (tx, rx),
    (CgCollectorBg::new(), CgViewBg::new(tx), rx)
);

/// Construct a cgroup module with a custom top-N.
pub fn with_top_n(top_n: usize) -> CgModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = CgCollectorBg::with_top_n(top_n);
    let view = CgViewBg::new(cmd_tx);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop cg` subcommand.
pub fn run(tick: u64, top_n: usize) -> anyhow::Result<()> {
    run_module(with_top_n(top_n), "systop - Cgroup Monitor", tick)
}
