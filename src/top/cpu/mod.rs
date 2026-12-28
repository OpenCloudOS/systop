// CPU monitoring module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `CpuModule` is a `ModuleAdapter` alias so the same
// Collector/View serves the home page, standalone `systop cpu`, daemon
// recording, and replay — no duplicated `MonitorModule` impl.

pub mod background;
pub mod collector;
pub mod oncpu;
pub mod selection;
pub mod view;

use std::io;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{CpuCollectorBg, CpuViewBg};

top_facade!(
    CpuModule,
    CpuCollectorBg,
    CpuViewBg,
    (tx, rx),
    (
        CpuCollectorBg::new().unwrap(),
        CpuViewBg::with_commands(None, tx),
        rx
    )
);

/// Construct a CPU module (used by standalone `systop cpu`, daemon, replay).
pub fn new(per_page: Option<usize>) -> io::Result<CpuModule> {
    let collector = CpuCollectorBg::new()?;
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let view = CpuViewBg::with_commands(per_page, cmd_tx);
    Ok(ModuleAdapter::new(collector, view, cmd_rx))
}

/// Entry point for `systop cpu` subcommand.
pub fn run(tick: u64, per_page: Option<usize>) -> io::Result<()> {
    run_module(new(per_page)?, "systop - CPU Monitor", tick).map_err(io::Error::other)
}
