// CPU topology module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `TopoModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod collector;
pub mod view;

use std::io;
use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{TopoCollectorBg, TopoViewBg};

top_facade!(
    TopoModule,
    TopoCollectorBg,
    TopoViewBg,
    (tx, rx),
    (TopoCollectorBg::new().unwrap(), TopoViewBg::new(tx), rx)
);

/// Construct a topology module (standalone `systop topo`, home page).
pub fn new() -> io::Result<TopoModule> {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = TopoCollectorBg::new()?;
    let view = TopoViewBg::new(cmd_tx);
    Ok(ModuleAdapter::new(collector, view, cmd_rx))
}

/// Entry point for `systop topo` subcommand.
pub fn run(tick: u64) -> io::Result<()> {
    run_module(new()?, "systop - CPU Topology", tick).map_err(io::Error::other)
}
