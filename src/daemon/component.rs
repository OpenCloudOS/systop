use anyhow::Result;

use super::config::DaemonConfig;

#[cfg(feature = "timeline")]
use super::timeline::taskstate::PmuSession;

/// Data handed from earlier components to later ones during startup.
/// Components start sequentially on one thread, so this is plain parameter
/// passing -- no shared mutable state and no synchronization primitive.
#[derive(Default)]
pub struct StartContext {
    #[cfg(feature = "timeline")]
    pub pmu_session: Option<PmuSession>,
}

/// Unified lifecycle for daemon-internal components (module / pmu / timeline / trigger).
///
/// runtime drives every registered component through the same pipeline so
/// feature-gated branches do not leak into the public flow:
///
/// 1. `preflight`    — validate/prepare resources BEFORE daemonize, while
///                     stdout/stderr still reach the terminal
/// 2. `print_banner` — write the component's startup banner
/// 3. `start`        — spawn background resources (threads, fds, mmap)
/// 4. `run`          — main-thread driver loop; non-driver components
///                     return immediately
/// 5. `stop`         — reverse-order shutdown (consumes the component)
/// 6. `status_section` — optional block rendered by `daemon status`
pub trait DaemonComponent: Send {
    fn name(&self) -> &'static str;

    /// Pre-daemonize validation / preparation. Runs in the original process
    /// before `daemonize()` redirects stdio to `/dev/null`, so any failure
    /// (or message) here reaches the user's terminal and aborts startup with
    /// a non-zero exit. Resources opened here (e.g. file descriptors) are
    /// inherited by the daemonized grandchild via `fork`. Default: no-op.
    fn preflight(&mut self) -> Result<()> {
        Ok(())
    }

    fn print_banner(&self, _config: &DaemonConfig) {}

    fn start(&mut self, _ctx: &mut StartContext) -> Result<()> {
        Ok(())
    }

    /// Main-thread driver. Components that own the daemon's primary loop
    /// (e.g. `module`) override this to block until shutdown. Background
    /// components (e.g. `pmu`, `trigger`) keep the default no-op so the
    /// runtime falls back to its idle loop.
    fn run(&mut self, _config: &DaemonConfig) -> Result<()> {
        Ok(())
    }

    fn stop(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}
