// EventFd and EpollWaker: non-blocking event notification primitives.
//
// EventFd wraps Linux eventfd(2) for lightweight inter-thread signaling.
// EpollWaker wraps epoll(7) to wait on multiple fds (perf_event fds +
// eventfd for shutdown) with a single syscall.
//
// All wakeup (write) operations are non-blocking — they never block the
// caller, making them safe to use from latency-sensitive reader threads.

use std::os::unix::io::RawFd;

// ============================================================================
// EventFd: lightweight inter-thread notification
// ============================================================================

/// Wrapper around Linux eventfd(2) for non-blocking inter-thread signaling.
///
/// Used to wake up writer threads when new data is available:
/// - Reader calls `notify()` (non-blocking write of 1)
/// - Writer calls `wait()` or `wait_timeout()` (blocks until notified)
///
/// The eventfd counter accumulates — multiple notify() calls before a single
/// wait() are coalesced, which is exactly what we want (batch wakeup).
pub struct EventFd {
    fd: RawFd,
}

impl EventFd {
    /// Create a new eventfd with EFD_NONBLOCK | EFD_CLOEXEC flags.
    /// The semaphore flag is NOT set — reads drain the full counter,
    /// which is ideal for "wake up and drain all pending work" semantics.
    pub fn new() -> std::io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    /// Non-blocking write to wake up the waiting thread.
    /// Adds `val` to the eventfd counter. The write never blocks because
    /// EFD_NONBLOCK is set. Returns true if the write succeeded.
    ///
    /// This is the "signal" side — called from reader threads.
    #[inline]
    pub fn notify(&self) -> bool {
        let val: u64 = 1;
        let ret = unsafe { libc::write(self.fd, &val as *const u64 as *const libc::c_void, 8) };
        ret == 8
    }

    /// Read (drain) the eventfd counter, resetting it to zero.
    /// Returns the counter value (number of accumulated notify() calls).
    /// Non-blocking: returns 0 if no notifications are pending.
    #[inline]
    pub fn drain(&self) -> u64 {
        let mut val: u64 = 0;
        let ret = unsafe { libc::read(self.fd, &mut val as *mut u64 as *mut libc::c_void, 8) };
        if ret == 8 { val } else { 0 }
    }

    /// Get the raw file descriptor (for epoll registration).
    #[inline]
    pub fn as_raw_fd(&self) -> RawFd {
        self.fd
    }

    /// Blocking wait until the eventfd is signaled (at least one notify()).
    ///
    /// Uses `poll(2)` to block until the eventfd becomes readable, then
    /// drains the counter. This is used for one-shot synchronization
    /// (e.g., waiting for the /proc snapshot to complete before starting
    /// reader threads).
    ///
    /// Returns the counter value (number of accumulated notify() calls).
    pub fn wait(&self) -> u64 {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let ret = unsafe { libc::poll(&mut pfd, 1, -1) };
            if ret > 0 && (pfd.revents & libc::POLLIN) != 0 {
                return self.drain();
            }
            // EINTR: retry
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                log::warn!("EventFd::wait poll error: {}", err);
                return 0;
            }
        }
    }
}

impl Drop for EventFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

// SAFETY: EventFd is just a file descriptor wrapper, safe to send across threads.
unsafe impl Send for EventFd {}
unsafe impl Sync for EventFd {}

// ============================================================================
// EpollWaker: wait on perf_event fds + eventfd with epoll
// ============================================================================

/// Token stored in epoll_event.data to identify which fd triggered.
/// Perf event fds use their index (0..N-1), shutdown eventfd uses u64::MAX.
const SHUTDOWN_TOKEN: u64 = u64::MAX;

/// epoll-based waker that monitors multiple perf_event fds and a shutdown eventfd.
///
/// The reader thread calls `wait()` which blocks until either:
/// 1. One or more perf_event fds have data ready (kernel sets EPOLLIN
///    after `wakeup_events` samples are collected)
/// 2. The shutdown eventfd is signaled (graceful termination)
///
/// All fds use **level-triggered** (LT) mode.  In 1:1 CPU-pinned mode each
/// reader monitors exactly one perf_event fd, so LT is safe: once the reader
/// drains its single ring buffer the fd becomes not-ready and `epoll_wait`
/// blocks again.  The `wakeup_events` batching semantic is fully preserved
/// because the kernel only marks the fd readable after N samples accumulate.
///
/// With LT the reader does NOT need to loop-drain until empty — a single
/// pass suffices.  If residual data remains, `epoll_wait` returns immediately
/// for another pass, which is correct behavior (not busy-polling, since there
/// is real data to process).
pub struct EpollWaker {
    epoll_fd: RawFd,
    /// Pre-allocated events buffer for epoll_wait results
    events: Vec<libc::epoll_event>,
}

impl EpollWaker {
    /// Create a new EpollWaker monitoring the given perf_event fds and a shutdown eventfd.
    ///
    /// - `perf_fds`: perf_event file descriptors (one per CPU/ring buffer)
    /// - `shutdown_fd`: eventfd used to signal graceful shutdown
    ///
    /// All fds are registered with EPOLLIN (level-triggered).
    pub fn new(perf_fds: &[RawFd], shutdown_fd: RawFd) -> std::io::Result<Self> {
        let epoll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }

        // Register each perf_event fd with EPOLLIN (level-triggered).
        // In 1:1 mode each reader has exactly one perf fd, so LT is safe:
        // the fd becomes not-ready once the ring buffer is drained.
        for (i, &pfd) in perf_fds.iter().enumerate() {
            let mut ev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: i as u64,
            };
            let ret = unsafe { libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_ADD, pfd, &mut ev) };
            if ret < 0 {
                // Clean up on failure
                unsafe {
                    libc::close(epoll_fd);
                }
                return Err(std::io::Error::last_os_error());
            }
        }

        // Register the shutdown eventfd (level-triggered — must not miss shutdown)
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: SHUTDOWN_TOKEN,
        };
        let ret = unsafe { libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_ADD, shutdown_fd, &mut ev) };
        if ret < 0 {
            unsafe {
                libc::close(epoll_fd);
            }
            return Err(std::io::Error::last_os_error());
        }

        // Pre-allocate events buffer: perf_fds + 1 (shutdown)
        let max_events = perf_fds.len() + 1;
        let events = vec![libc::epoll_event { events: 0, u64: 0 }; max_events];

        Ok(Self { epoll_fd, events })
    }

    /// Wait for events with a timeout in milliseconds.
    /// Returns `true` if perf events are ready, `false` if shutdown was signaled.
    ///
    /// `timeout_ms`: -1 = block forever, 0 = non-blocking poll, >0 = timeout in ms.
    pub fn wait(&mut self, timeout_ms: i32) -> bool {
        let max_events = self.events.len() as i32;
        let n = unsafe {
            libc::epoll_wait(
                self.epoll_fd,
                self.events.as_mut_ptr(),
                max_events,
                timeout_ms,
            )
        };

        if n <= 0 {
            // Timeout or error (EINTR) — treat as "no data, keep running"
            return true;
        }

        // Check if shutdown was signaled
        for i in 0..n as usize {
            if self.events[i].u64 == SHUTDOWN_TOKEN {
                return false; // Shutdown requested
            }
        }

        true // Perf data ready
    }
}

impl Drop for EpollWaker {
    fn drop(&mut self) {
        if self.epoll_fd >= 0 {
            unsafe {
                libc::close(self.epoll_fd);
            }
        }
    }
}

// ============================================================================
// WriterWaker: epoll wrapper for writer threads (wakeup + shutdown eventfds)
// ============================================================================

/// epoll_event.data token for the wakeup eventfd in WriterWaker.
const WAKEUP_TOKEN: u64 = 0;
/// epoll_event.data token for the single-fd variant of task registration
/// (retained for backward compatibility with callers using
/// `new_with_task_fd(Some(fd))`; multi-fd path uses TASK_TOKEN_BASE + i).
const TASK_TOKEN: u64 = 1;
/// Base value for per-CPU task fd tokens registered by
/// `new_with_task_fds`. Tokens are `TASK_TOKEN_BASE + cpu_index`.
/// Chosen well above WAKEUP_TOKEN and TASK_TOKEN to avoid collision
/// and well below SHUTDOWN_TOKEN.
const TASK_TOKEN_BASE: u64 = 100;

/// Result of a `WriterWaker::wait()` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    /// Woken up by the wakeup eventfd — new data is available.
    Data,
    /// Woken up by the shutdown eventfd — graceful termination requested.
    Shutdown,
}

/// epoll-based waker for writer threads that monitors two eventfds:
///
/// 1. **Wakeup eventfd** — signaled by reader threads when new data is pushed
///    to the writer's queue.  Level-triggered so no data is missed.
/// 2. **Shutdown eventfd** — signaled on graceful shutdown to wake up the
///    writer immediately instead of waiting for the next data push.
///
/// `epoll_wait` is called with timeout = -1 (infinite), which means the
/// writer thread sleeps with **zero timer interrupts** until one of the two
/// eventfds fires.  This eliminates the periodic hrtimer wakeups that the
/// old timeout-based polling caused.
///
/// # Usage
///
/// ```ignore
/// let waker = WriterWaker::new(&wakeup_efd, shutdown_efd.as_deref(), "data-writer-n0")?;
/// loop {
///     match waker.wait() {
///         WakeReason::Data     => { /* drain queue and process */ }
///         WakeReason::Shutdown => break,
///     }
/// }
/// ```
pub struct WriterWaker {
    epoll_fd: RawFd,
    /// Keep a reference to the wakeup eventfd so we can drain it after wake.
    wakeup_efd: std::sync::Arc<EventFd>,
    /// Reusable epoll_event buffer.
    ///
    /// Allocated once at construction and resized to `max(task_fds + 2, 3)`.
    /// `wait_with_timeout` hands this buffer directly to `epoll_wait`, so
    /// each wake costs zero heap allocations — previously this was a
    /// `Vec::new` per call (~200-500 ns at 2 CPUs, ~3 KiB at 208 CPUs).
    ///
    /// `&mut self` is required on `wait_with_timeout` because of this
    /// field; each waker is owned by exactly one writer thread so the
    /// exclusive borrow is free of contention.
    events: Vec<libc::epoll_event>,
}

impl WriterWaker {
    /// Create a new `WriterWaker`.
    ///
    /// - `wakeup_efd`: eventfd signaled by reader threads when new data is available.
    /// - `shutdown_efd`: optional eventfd signaled on graceful shutdown.
    /// - `name`: thread name for error log messages.
    ///
    /// All fds are registered as **level-triggered** EPOLLIN.
    pub fn new(
        wakeup_efd: &std::sync::Arc<EventFd>,
        shutdown_efd: Option<&std::sync::Arc<EventFd>>,
        name: &str,
    ) -> Result<Self, String> {
        Self::new_with_task_fd(wakeup_efd, shutdown_efd, None, name)
    }

    /// Extended constructor that also monitors a perf-event fd (e.g. the
    /// task-tracking ring owned by the Systop Writer in the V2 architecture).
    ///
    /// Any activity on `task_fd` causes `wait()` to return `WakeReason::Data`,
    /// so the caller must drain both the MPSC channel *and* the task ring
    /// on every wake.
    pub fn new_with_task_fd(
        wakeup_efd: &std::sync::Arc<EventFd>,
        shutdown_efd: Option<&std::sync::Arc<EventFd>>,
        task_fd: Option<RawFd>,
        name: &str,
    ) -> Result<Self, String> {
        let task_fds: Vec<RawFd> = task_fd.into_iter().collect();
        Self::new_with_task_fds(wakeup_efd, shutdown_efd, &task_fds, name)
    }

    /// Per-CPU variant of [`new_with_task_fd`]: register **every** task-event
    /// fd (one per online CPU, in the V2 architecture) into the same epoll
    /// instance so the Systop Writer can sleep in a single blocking
    /// `epoll_wait` call and be woken by whichever CPU's ring first hits
    /// its `wakeup_watermark` threshold.
    ///
    /// Architectural rationale:
    /// - Previously the Systop Writer polled every 10 ms regardless of
    ///   activity. At 208 CPUs × per-sweep cost this was ~0.1% of a core
    ///   even when nothing was happening.
    /// - With epoll registration the thread sleeps **indefinitely** when
    ///   all rings are quiet and the DictWrite queue is empty. This
    ///   matches `perf record`'s `evlist__poll(-1)` strategy.
    /// - The epoll events buffer is dynamically sized in `wait()` to
    ///   accommodate up to `N_cpus + 2` concurrent wakeups (wakeup_efd
    ///   + shutdown_efd + per-CPU tasks).
    pub fn new_with_task_fds(
        wakeup_efd: &std::sync::Arc<EventFd>,
        shutdown_efd: Option<&std::sync::Arc<EventFd>>,
        task_fds: &[RawFd],
        name: &str,
    ) -> Result<Self, String> {
        let epoll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll_fd < 0 {
            return Err(format!(
                "{}: epoll_create1 failed: {}",
                name,
                std::io::Error::last_os_error()
            ));
        }

        // Register wakeup eventfd (level-triggered)
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: WAKEUP_TOKEN,
        };
        let ret = unsafe {
            libc::epoll_ctl(
                epoll_fd,
                libc::EPOLL_CTL_ADD,
                wakeup_efd.as_raw_fd(),
                &mut ev,
            )
        };
        if ret < 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                libc::close(epoll_fd);
            }
            return Err(format!("{}: epoll_ctl(wakeup) failed: {}", name, err));
        }

        // Register shutdown eventfd (level-triggered — must not miss shutdown)
        if let Some(sefd) = shutdown_efd {
            let mut sev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: SHUTDOWN_TOKEN,
            };
            let sret = unsafe {
                libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_ADD, sefd.as_raw_fd(), &mut sev)
            };
            if sret < 0 {
                log::warn!(
                    "{}: epoll_ctl(shutdown) failed: {}, shutdown will rely on running flag",
                    name,
                    std::io::Error::last_os_error()
                );
            }
        }

        // Register every per-CPU task fd. Tokens 100..100+N to keep them
        // distinct from WAKEUP_TOKEN (0), TASK_TOKEN (1) and
        // SHUTDOWN_TOKEN (u64::MAX). The exact token value does not
        // matter for the draining logic (the Systop Writer sweeps all
        // rings on any Data wake), but using distinct values aids
        // diagnostics (e.g. if we ever want to tally per-CPU wake rate).
        for (i, &tfd) in task_fds.iter().enumerate() {
            let token = TASK_TOKEN_BASE + i as u64;
            let mut tev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: token,
            };
            let tret = unsafe { libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_ADD, tfd, &mut tev) };
            if tret < 0 {
                let err = std::io::Error::last_os_error();
                unsafe {
                    libc::close(epoll_fd);
                }
                return Err(format!(
                    "{}: epoll_ctl(task_fd[{}] = {}) failed: {}",
                    name, i, tfd, err,
                ));
            }
        }

        // Pre-allocate the reusable epoll_event buffer.
        //
        // Size = task_fds + 2 (wakeup + shutdown), floored at 3 so the
        // single-fd/no-fd variants still have a sensible minimum. This
        // matches what `wait_with_timeout` used to allocate per call.
        let cap = (task_fds.len() + 2).max(3);
        let events = vec![libc::epoll_event { events: 0, u64: 0 }; cap];

        Ok(Self {
            epoll_fd,
            wakeup_efd: std::sync::Arc::clone(wakeup_efd),
            events,
        })
    }

    /// Block until either the wakeup, task or shutdown eventfd fires.
    ///
    /// Returns `WakeReason::Shutdown` if the shutdown eventfd fired;
    /// otherwise returns `WakeReason::Data` (covering both channel wakeups
    /// and task-fd activity). The wakeup eventfd counter is drained
    /// automatically on channel wakeups.
    ///
    /// On `EINTR` or spurious wakeup, returns `WakeReason::Data` so the
    /// caller re-checks its queue (which will be empty — harmless).
    #[inline]
    pub fn wait(&mut self) -> WakeReason {
        self.wait_with_timeout(-1)
    }

    /// Like [`wait`] but returns after at most `timeout_ms` milliseconds
    /// even without any eventfd activity. Used by the Systop Writer to
    /// periodically drain per-CPU task rings without a dedicated epoll
    /// registration per CPU (which would be costly on 100+ core hosts).
    ///
    /// Returns `WakeReason::Data` on timeout (caller still drains; harmless
    /// if everything is empty).
    #[inline]
    pub fn wait_with_timeout(&mut self, timeout_ms: i32) -> WakeReason {
        // Reuse the pre-allocated events buffer — zero heap allocations
        // per wake cycle. Each WriterWaker is owned by a single writer
        // thread, so the `&mut self` borrow is uncontended.
        let cap = self.events.len() as i32;
        let n =
            unsafe { libc::epoll_wait(self.epoll_fd, self.events.as_mut_ptr(), cap, timeout_ms) };

        let count = if n < 0 { 0 } else { n as usize };
        let mut saw_wakeup = false;
        for ev in self.events.iter().take(count) {
            if ev.u64 == SHUTDOWN_TOKEN {
                // Shutdown takes precedence over everything else.
                return WakeReason::Shutdown;
            }
            if ev.u64 == WAKEUP_TOKEN {
                saw_wakeup = true;
            }
            // TASK_TOKEN, TASK_TOKEN_BASE+i, or any other tokens:
            // fall through to Data — caller sweeps all task rings.
        }
        if saw_wakeup {
            // Drain only when the wakeup eventfd actually fired; otherwise
            // we would lose a pending notification that we have not yet
            // observed as an epoll event.
            self.wakeup_efd.drain();
        }
        WakeReason::Data
    }
}

impl Drop for WriterWaker {
    fn drop(&mut self) {
        if self.epoll_fd >= 0 {
            unsafe {
                libc::close(self.epoll_fd);
            }
        }
    }
}

// SAFETY: WriterWaker is a file descriptor + Arc, safe to send across threads.
unsafe impl Send for WriterWaker {}
unsafe impl Sync for WriterWaker {}
