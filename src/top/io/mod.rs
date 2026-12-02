// IO monitoring module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `IoModule` is a `ModuleAdapter` alias. `new()` is the
// homepage-embedded variant (no ProcessCollector); `new_standalone(tick)` is
// for `systop io` (own ProcessCollector).

pub mod background;
pub mod collector;
pub mod view;

use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{IoCollectorBg, IoViewBg};

top_facade!(
    IoModule,
    IoCollectorBg,
    IoViewBg,
    (tx, rx),
    tick,
    (IoCollectorBg::new_standalone(tick), IoViewBg::new(tx), rx)
);

/// Embedded in the homepage (no own ProcessCollector).
#[cfg_attr(not(feature = "module"), allow(dead_code))]
pub fn new() -> IoModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = IoCollectorBg::new();
    let view = IoViewBg::new(cmd_tx);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Standalone `systop io` with its own ProcessCollector.
pub fn new_standalone(tick: u64) -> IoModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = IoCollectorBg::new_standalone(tick);
    let view = IoViewBg::new(cmd_tx);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop io` subcommand.
pub fn run(tick: u64) -> anyhow::Result<()> {
    run_module(new_standalone(tick), "systop - IO Monitor", tick)
}
