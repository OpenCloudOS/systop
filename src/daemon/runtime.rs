// Daemon runtime — main loop and startup logic
//
// Drives every registered DaemonComponent through the same five-step
// lifecycle (banner → start → run → stop), keeping public flow free of
// `#[cfg]` branches. Component registration is the only place where
// feature gates appear in this file.

use std::fs;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use super::component::{DaemonComponent, StartContext};
use super::config::DaemonConfig;
use super::process::{
    RUNNING, daemonize, install_signal_handlers, is_process_running, read_pid_file,
    remove_pid_file, remove_status_file, write_pid_file, write_status_file,
};
use super::util::{
    clean_output_dir, init_logging, raise_core_limit, raise_fd_limit, sleep_interruptible,
};

pub fn start_daemon(config: DaemonConfig) -> Result<()> {
    if config.pid_file.exists()
        && let Ok(pid) = read_pid_file(&config.pid_file)
    {
        if is_process_running(pid) {
            bail!("daemon is already running (PID {})", pid);
        }
        remove_pid_file(&config.pid_file);
    }

    let effective_log_dir = config
        .log_dir
        .clone()
        .unwrap_or_else(|| config.output_dir.clone());

    fs::create_dir_all(&config.output_dir)
        .with_context(|| format!("failed to create output directory: {:?}", config.output_dir))?;
    fs::create_dir_all(&effective_log_dir)
        .with_context(|| format!("failed to create log directory: {:?}", effective_log_dir))?;

    if config.clean {
        clean_output_dir(&config.output_dir)?;
        if effective_log_dir != config.output_dir {
            clean_output_dir(&effective_log_dir)?;
        }
    }

    init_logging(&config.log_level, Some(&effective_log_dir))?;

    let mut components = super::collect_components(&config)?;
    if components.is_empty() {
        bail!(
            "No modules, PMU profiling, or trigger rules configured. \
            Nothing to do. Please specify --modules, enable [pmu], or enable [trigger]."
        );
    }

    let component_names: Vec<&'static str> = components.iter().map(|c| c.name()).collect();
    super::util::print_startup_banner(&config, &component_names);
    for component in &components {
        component.print_banner(&config);
    }

    if let Some(parent) = config.pid_file.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create PID file directory: {:?}", parent))?;
    }

    // Component preflight runs BEFORE daemonize so failures (e.g. PMU reuse
    // incompatibility) surface to the terminal with a non-zero exit, instead
    // of dying silently in the daemonized grandchild (stdio → /dev/null).
    // File descriptors opened here are inherited across the double-fork.
    for component in &mut components {
        component
            .preflight()
            .with_context(|| format!("component '{}' preflight failed", component.name()))?;
    }

    if !config.foreground {
        daemonize()?;
    } else {
        super::util::print_daemon_started(std::process::id(), true);
    }

    #[cfg(feature = "pmu")]
    pin_main_thread_to_node0();

    if let Err(e) = raise_fd_limit() {
        log::warn!(
            "Failed to raise fd limit: {}. PMU may fail on large machines.",
            e
        );
    }

    if let Err(e) = raise_core_limit() {
        log::warn!(
            "Failed to raise core limit: {}; coredump may be disabled",
            e
        );
    }

    write_pid_file(&config.pid_file)?;
    write_status_file(&config.pid_file, &config)?;
    install_signal_handlers()?;

    let result = drive_components(&config, &mut components);

    while let Some(component) = components.pop() {
        if let Err(e) = component.stop() {
            log::warn!("component stop error: {:#}", e);
        }
    }

    remove_pid_file(&config.pid_file);
    remove_status_file(&config.pid_file);
    log::info!("Daemon stopped.");

    result
}

fn drive_components(
    config: &DaemonConfig,
    components: &mut [Box<dyn DaemonComponent>],
) -> Result<()> {
    let mut ctx = StartContext::default();
    for component in components.iter_mut() {
        component
            .start(&mut ctx)
            .with_context(|| format!("component '{}' failed to start", component.name()))?;
    }

    for component in components.iter_mut() {
        component
            .run(config)
            .with_context(|| format!("component '{}' run loop failed", component.name()))?;
    }

    if RUNNING.load(Ordering::SeqCst) {
        idle_loop();
    }

    Ok(())
}

fn idle_loop() {
    let interval = Duration::from_millis(1000);
    log::info!("Daemon idle loop started, interval=1000ms");
    while RUNNING.load(Ordering::SeqCst) {
        sleep_interruptible(interval);
    }
    log::info!("Daemon idle loop stopped");
}

#[cfg(feature = "pmu")]
fn pin_main_thread_to_node0() {
    use super::pmu::thread::{NumaTopology, set_cpu_affinity};
    let topo = match NumaTopology::detect() {
        Ok(t) => t,
        Err(e) => {
            log::warn!(
                "pin_main_thread_to_node0: detect NUMA topology failed: {}",
                e
            );
            return;
        }
    };
    let Some(node0) = topo.nodes.first() else {
        log::warn!("pin_main_thread_to_node0: no NUMA nodes detected");
        return;
    };
    if let Err(e) = set_cpu_affinity(&node0.cpus) {
        log::warn!(
            "pin_main_thread_to_node0: failed to pin main thread to node {} cpus: {}",
            node0.node_id,
            e
        );
    } else {
        log::info!(
            "Main thread pinned to NUMA node {} ({} CPUs) for first-touch locality",
            node0.node_id,
            node0.cpus.len()
        );
    }
}
