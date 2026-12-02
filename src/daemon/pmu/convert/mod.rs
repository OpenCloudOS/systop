// .pmu → perf.data converter.
//
// Split into cohesive sub-modules:
//   * `comm_synth`  — COMM synthesis + kernel text range discovery,
//   * `core`        — top-level orchestration (`convert_pmu_with_filter`).

mod comm_synth;
mod core;

// ---- Public API ----

// `ConvertStats` is currently only observed field-by-field by callers
// (e.g. `main.rs` reads `stats.samples_written`), so no binary actually
// *names* the type. Keep it re-exported anyway so external callers that
// want to return/forward the struct can do so without reaching into
// the private `core` submodule — silence the otherwise-noisy
// `unused_imports` lint that fires on the current workspace.
#[cfg(test)]
pub use self::core::convert_pmu_to_perf_data;
#[allow(unused_imports)]
pub use self::core::{ConvertStats, SliceConvertOptions, convert_pmu_with_filter};

#[cfg(test)]
mod tests;
