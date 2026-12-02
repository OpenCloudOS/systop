// VMM - Virtual Machine Monitor module
//
// Thin facade over the background Collector/View implementation in
// `background.rs`. `VmmModule` is a `ModuleAdapter` alias.

pub mod background;
pub mod collector;
/// BPF-backed KVM exit reason accounting (requires the `ebpf` feature).
#[cfg(feature = "ebpf")]
pub mod kvm_exit;
mod kvm_stats;
pub mod view;

use std::io;
use std::sync::mpsc;

use crate::framework::app_runner::run_module;
use crate::framework::background::ModuleAdapter;
use crate::top::top_facade;

pub use background::{VmmCollectorBg, VmmViewBg};

top_facade!(
    VmmModule,
    VmmCollectorBg,
    VmmViewBg,
    (tx, rx),
    tick,
    (VmmCollectorBg::new(tick), VmmViewBg::new(tx), rx)
);

/// Construct a VMM module (standalone `systop vmm`, daemon, replay, home).
pub fn new(tick: u64) -> VmmModule {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let collector = VmmCollectorBg::new(tick);
    let view = VmmViewBg::new(cmd_tx);
    ModuleAdapter::new(collector, view, cmd_rx)
}

/// Entry point for `systop vmm` subcommand.
pub fn run(interval: u64) -> io::Result<()> {
    run_module(new(interval), "systop - Virtual Machine Monitor", interval)
        .map_err(io::Error::other)
}
