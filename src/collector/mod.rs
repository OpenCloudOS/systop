// Data collection layer
//
// Provides common file reading utilities optimized for
// procfs/sysfs access patterns. All modules share these
// collectors for consistent high-performance data gathering.

pub mod msr;
pub mod process_backend;
pub mod procfs;
pub mod procfs_backend;
pub mod psi;
pub mod sysfs;
pub mod task_iter_backend;
pub mod zero_copy;
