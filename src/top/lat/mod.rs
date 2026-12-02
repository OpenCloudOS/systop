// Latency distribution monitoring module (bio + runq histograms via eBPF).
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `LatModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod hist;
pub mod source;
pub mod view;

use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{LatCollectorBg, LatViewBg};

top_facade!(
    LatModule,
    LatCollectorBg,
    LatViewBg,
    (_tx, rx),
    (LatCollectorBg::new(), LatViewBg::new(), rx)
);

/// Construct a latency module (standalone `systop lat`, home page).
pub fn new() -> LatModule {
    let collector = LatCollectorBg::new();
    let view = LatViewBg::new();
    let (_cmd_tx, cmd_rx) = mpsc::channel();
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop lat` subcommand.
pub fn run(tick: u64) -> anyhow::Result<()> {
    run_module(new(), "systop - Latency Distributions", tick)
}
