// Homepage module - system overview dashboard
//
// The homepage is split into a background `Collector` (heavy aggregation of all
// sub-module collectors) and a UI `View`, wired through `framework::background`.
// See `background.rs`.

pub mod background;
pub mod collector;
pub mod process;
pub mod process_detail;
pub mod process_profiler;
pub mod view;

pub use background::build_home_runner;
