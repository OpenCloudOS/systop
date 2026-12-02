use std::os::unix::io::RawFd;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;

use anyhow::{Context, Result};

use super::{TriggerConfig, TriggerManager};
use crate::daemon::process::RUNNING;

pub(crate) struct TriggerMonitor {
    shutdown_fd: RawFd,
    handle: Option<JoinHandle<Result<()>>>,
}

impl TriggerMonitor {
    pub(crate) fn stop(mut self) -> Result<()> {
        self.signal_shutdown();
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(result) => result,
                Err(_) => anyhow::bail!("trigger monitor thread panicked"),
            }?;
        }
        Ok(())
    }

    fn signal_shutdown(&self) {
        let val: u64 = 1;
        unsafe {
            libc::write(
                self.shutdown_fd,
                &val as *const u64 as *const libc::c_void,
                8,
            );
        }
    }
}

impl Drop for TriggerMonitor {
    fn drop(&mut self) {
        self.signal_shutdown();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        unsafe {
            libc::close(self.shutdown_fd);
        }
    }
}

pub(crate) fn start(config: &TriggerConfig) -> Result<TriggerMonitor> {
    let mut manager = TriggerManager::new(config).map_err(|e| {
        log::error!("Failed to initialize TriggerManager: {:#}", e);
        e
    })?;
    log::info!(
        "TriggerManager initialized with {} active rules",
        manager.active_rule_count()
    );

    let ring_fds = manager.ring_buf_fds();
    if ring_fds.is_empty() {
        log::warn!("trigger monitor started without readable ring buffer fds");
    }

    let shutdown_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if shutdown_fd < 0 {
        anyhow::bail!(
            "failed to create trigger shutdown eventfd: {}",
            std::io::Error::last_os_error()
        );
    }

    let thread_shutdown_fd = unsafe { libc::dup(shutdown_fd) };
    if thread_shutdown_fd < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(shutdown_fd);
        }
        anyhow::bail!("failed to duplicate trigger shutdown eventfd: {}", err);
    }

    let handle = std::thread::Builder::new()
        .name("trigger-monitor".to_string())
        .spawn(move || run(manager, ring_fds, thread_shutdown_fd))
        .context("failed to spawn trigger monitor thread")?;

    Ok(TriggerMonitor {
        shutdown_fd,
        handle: Some(handle),
    })
}

fn run(mut manager: TriggerManager, ring_fds: Vec<RawFd>, shutdown_fd: RawFd) -> Result<()> {
    const SHUTDOWN_TOKEN: u64 = u64::MAX;
    const TIMER_TOKEN: u64 = u64::MAX - 1;

    let epoll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epoll_fd < 0 {
        unsafe {
            libc::close(shutdown_fd);
        }
        anyhow::bail!(
            "trigger epoll_create1 failed: {}",
            std::io::Error::last_os_error()
        );
    }

    let timer_fd = unsafe {
        libc::timerfd_create(
            libc::CLOCK_MONOTONIC,
            libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
        )
    };
    if timer_fd < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(epoll_fd);
            libc::close(shutdown_fd);
        }
        anyhow::bail!("trigger timerfd_create failed: {}", err);
    }

    let timer_spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: 1,
            tv_nsec: 0,
        },
    };
    if unsafe { libc::timerfd_settime(timer_fd, 0, &timer_spec, std::ptr::null_mut()) } < 0 {
        log::warn!(
            "trigger timerfd_settime failed: {}",
            std::io::Error::last_os_error()
        );
    }

    let register_fd = |fd: RawFd, token: u64| -> Result<()> {
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: token,
        };
        if unsafe { libc::epoll_ctl(epoll_fd, libc::EPOLL_CTL_ADD, fd, &mut event) } < 0 {
            anyhow::bail!(
                "trigger epoll_ctl failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    };

    for (idx, fd) in ring_fds.iter().copied().enumerate() {
        register_fd(fd, idx as u64)?;
    }
    register_fd(shutdown_fd, SHUTDOWN_TOKEN)?;
    register_fd(timer_fd, TIMER_TOKEN)?;

    let mut events = vec![libc::epoll_event { events: 0, u64: 0 }; ring_fds.len() + 2];
    log::info!("trigger monitor started (ring_fds={})", ring_fds.len());

    let result = loop {
        let n = unsafe { libc::epoll_wait(epoll_fd, events.as_mut_ptr(), events.len() as i32, -1) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Err(anyhow::anyhow!("trigger epoll_wait failed: {}", err));
        }

        let mut should_stop = false;
        let mut should_drain = false;
        let mut should_flush = false;

        for event in events.iter().take(n as usize) {
            match event.u64 {
                SHUTDOWN_TOKEN => should_stop = true,
                TIMER_TOKEN => should_flush = true,
                _ => should_drain = true,
            }
        }

        if should_stop || !RUNNING.load(Ordering::SeqCst) {
            break Ok(());
        }

        if should_flush {
            drain_fd(timer_fd);
            if let Err(e) = manager.flush() {
                log::warn!("trigger flush error: {:#}", e);
            }
        }

        if should_drain {
            match manager.drain_and_write() {
                Ok(count) if count > 0 => log::debug!("trigger: {} events written", count),
                Err(e) => log::warn!("trigger drain error: {:#}", e),
                _ => {}
            }
        }
    };

    manager.cleanup();
    unsafe {
        libc::close(timer_fd);
        libc::close(epoll_fd);
        libc::close(shutdown_fd);
    }
    log::info!("trigger monitor stopped");
    result
}

fn drain_fd(fd: RawFd) {
    let mut val: u64 = 0;
    loop {
        let ret = unsafe { libc::read(fd, &mut val as *mut u64 as *mut libc::c_void, 8) };
        if ret != 8 {
            break;
        }
    }
}
