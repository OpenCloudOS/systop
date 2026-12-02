// Library crate root - exports modules for benchmarks and integration tests
//
// The main binary is in main.rs; this lib.rs allows external access
// (benchmarks, integration tests) to internal modules.

pub mod collector;
#[cfg(feature = "daemon")]
pub mod daemon;
pub mod framework;
#[cfg(feature = "top")]
pub mod snapshot;
#[cfg(feature = "top")]
pub mod top;
