// Network monitoring module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `NetModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod collector;
pub mod qdisc;
pub mod softnet;
pub mod view;

use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{NetCollectorBg, NetViewBg};

top_facade!(
    NetModule,
    NetCollectorBg,
    NetViewBg,
    (tx, rx),
    (NetCollectorBg::new(), NetViewBg::new(tx), rx)
);

/// Construct a network module (standalone `systop net`, daemon, replay, home).
pub fn new() -> NetModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = NetCollectorBg::new();
    let view = NetViewBg::new(cmd_tx);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop net` subcommand.
pub fn run(tick: u64) -> anyhow::Result<()> {
    run_module(new(), "systop - Network Monitor", tick)
}
