// Memory monitoring module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `MemModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod collector;
pub mod view;

use std::io;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{MemCollectorBg, MemViewBg};

top_facade!(
    MemModule,
    MemCollectorBg,
    MemViewBg,
    (_tx, rx),
    (MemCollectorBg::new().unwrap(), MemViewBg::new(), rx)
);

/// Construct a memory module (standalone `systop mem`, daemon, replay).
pub fn new() -> io::Result<MemModule> {
    let collector = MemCollectorBg::new()?;
    let view = MemViewBg::new();
    let (_cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    Ok(ModuleAdapter::new(collector, view, cmd_rx))
}

/// Entry point for `systop mem` subcommand.
pub fn run(tick: u64) -> io::Result<()> {
    run_module(new()?, "systop - Memory Monitor", tick).map_err(io::Error::other)
}
