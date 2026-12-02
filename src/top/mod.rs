// Real-time monitoring modules (TUI top-like views)
//
// Each sub-module provides:
// - collector: data collection from /proc, /sys, MSR, etc.
// - view: TUI rendering (ratatui)
// - mod: MonitorModule impl + standalone `run()` entry

pub mod cg;
pub mod cpu;
pub mod home;
pub mod io;
pub mod irq;
#[cfg(feature = "ebpf")]
pub mod lat;
pub mod mem;
pub mod msr;
pub mod net;
pub mod numa;
pub mod topo;
pub mod vmm;

/// Generate the shared `ModuleAdapter` alias and homepage factory.
///
/// `$tx`/`$rx` are passed in explicitly so the caller's build expression can
/// refer to the channel endpoints; macro hygiene would otherwise keep local
/// bindings in the macro's syntax context.
macro_rules! top_facade {
    ($module:ident, $collector:ty, $view:ty, ($tx:ident, $rx:ident), $build:expr) => {
        /// A `ModuleAdapter` over the native Collector/View.
        pub type $module = $crate::framework::background::ModuleAdapter<$collector, $view>;

        /// Lazy factory for the homepage `BackgroundRunner`.
        pub fn factory() -> impl FnOnce() -> (
            $collector,
            $view,
            ::std::sync::mpsc::Receiver<Box<dyn ::std::any::Any + Send>>,
        ) {
            || {
                let ($tx, $rx) = ::std::sync::mpsc::channel();
                $build
            }
        }
    };
    ($module:ident, $collector:ty, $view:ty, ($tx:ident, $rx:ident), $tick:ident, $build:expr) => {
        /// A `ModuleAdapter` over the native Collector/View.
        pub type $module = $crate::framework::background::ModuleAdapter<$collector, $view>;

        /// Lazy factory for the homepage `BackgroundRunner`.
        pub fn factory(
            $tick: u64,
        ) -> impl FnOnce() -> (
            $collector,
            $view,
            ::std::sync::mpsc::Receiver<Box<dyn ::std::any::Any + Send>>,
        ) {
            move || {
                let ($tx, $rx) = ::std::sync::mpsc::channel();
                $build
            }
        }
    };
}
pub(crate) use top_facade;
