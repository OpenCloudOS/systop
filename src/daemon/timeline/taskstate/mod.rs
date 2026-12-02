mod collector;
pub mod config;
pub mod file;
mod format;
mod identity;
pub mod lifecycle;

pub(crate) fn collector_preflight(config: &config::TaskstateConfig) -> anyhow::Result<()> {
    collector::preflight(config).map(|_| ())
}

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::daemon::StatusReporter;
use crate::daemon::component::{DaemonComponent, StartContext};
use crate::daemon::config::{DaemonConfig, DaemonTomlConfig};
use crate::daemon::pmu::core::pmu_file::PmuFileHeader;

#[derive(Debug, Clone)]
pub struct PmuSession {
    pub path: PathBuf,
    pub header: PmuFileHeader,
    pub file_size: u64,
    pub offset_ns: u64,
}

struct Taskstate {
    config: config::TaskstateConfig,
    targets: Option<identity::Targets>,
    worker: Option<collector::Worker>,
}

impl DaemonComponent for Taskstate {
    fn name(&self) -> &'static str {
        "taskstate"
    }

    fn preflight(&mut self) -> Result<()> {
        // Single-file lifecycle: reuse the newest existing ring and remove
        // every other timeline segment, so long-running hosts keep exactly
        // one `capacity_mb` file. This runs on the real startup path only —
        // `daemon dryrun` calls `collector_preflight` (read-only) instead.
        let dir = self
            .config
            .output
            .parent()
            .context("timeline output has no parent directory")?;
        let capacity_bytes = self.config.capacity_mb * 1024 * 1024;
        let plan = lifecycle::plan_for(dir, &self.config.output, capacity_bytes);
        let report = lifecycle::enforce(&plan, true);
        self.config.output = plan.decision.path().to_path_buf();

        let tag = if plan.decision.is_reuse() {
            "[REUSED]"
        } else {
            "[NEW]"
        };
        println!(
            "  taskstate · {} process(es) · {tag} {} · ring ceiling {} MiB · cleanup: {} removed, {} failed, {} bytes freed",
            self.config.target_pids.len(),
            self.config.output.display(),
            capacity_bytes / (1024 * 1024),
            report.deleted,
            report.failures,
            report.freed_bytes,
        );

        self.targets = Some(collector::preflight(&self.config)?);
        Ok(())
    }

    fn start(&mut self, ctx: &mut StartContext) -> Result<()> {
        let session = ctx
            .pmu_session
            .clone()
            .context("PMU must start before taskstate")?;
        self.worker = Some(collector::Worker::start(
            &self.config,
            self.targets
                .take()
                .context("taskstate must complete preflight before startup")?,
            session,
        )?);
        Ok(())
    }

    fn stop(mut self: Box<Self>) -> Result<()> {
        if let Some(worker) = self.worker.take() {
            worker.stop()?;
        }
        Ok(())
    }
}

pub fn build(config: &DaemonConfig) -> Result<Option<Box<dyn DaemonComponent>>> {
    let Some(settings) = &config.taskstate_config else {
        return Ok(None);
    };
    Ok(Some(Box::new(Taskstate {
        config: settings.clone(),
        targets: None,
        worker: None,
    })))
}

pub struct StatusReporterImpl;

impl StatusReporter for StatusReporterImpl {
    fn print_toml_config(&self, toml: &DaemonTomlConfig) {
        let Some(config) = toml
            .timeline
            .as_ref()
            .filter(|c| c.enabled.unwrap_or(false))
        else {
            return;
        };
        println!(
            "  Timeline:    enabled · long waits only · targets {:?}",
            config.target_pids.as_deref().unwrap_or_default()
        );
        println!(
            "  Timeline:    single-file ring · ceiling = capacity_mb · reuses the newest segment, rebuilds on identity mismatch, removes legacy segments"
        );
    }

    fn print_runtime_stats(&self, output_dir: &str, _uptime_secs: u64, _pid: i32) -> bool {
        let Ok(entries) = std::fs::read_dir(output_dir) else {
            return false;
        };
        let mut printed = false;
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "taskstate")
            {
                printed |= self.print_file_details(&path, &entry.file_name().to_string_lossy());
            }
        }
        printed
    }

    fn print_file_details(&self, path: &Path, name: &str) -> bool {
        if path
            .extension()
            .is_none_or(|extension| extension != "taskstate")
        {
            return false;
        }
        match file::Reader::open(path) {
            Ok(reader) => println!("  Taskstate {name}: {:?}", reader.header()),
            Err(error) => println!("  Taskstate {name}: unavailable ({error:#})"),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::config::DaemonStartOptions;

    fn parse(body: &str) -> Result<DaemonConfig> {
        DaemonConfig::from_toml(
            &toml::from_str(body)?,
            DaemonStartOptions {
                config_path: "test.toml".into(),
                pid_file: "test.pid".into(),
                foreground: true,
                clean: false,
                default_output_dir: "test-output".into(),
            },
        )
    }

    #[test]
    fn requires_pmu_mmaps_and_rejects_legacy_keys() {
        for body in [
            "[pmu]\nenabled=false\n[timeline]\nenabled=true\ntarget_pids=[1]",
            "[pmu]\nenabled=true\nmmap_events=false\n[timeline]\nenabled=true\ntarget_pids=[1]",
            "[pmu]\nenabled=true\ntimeline=true\n[timeline]\nenabled=true\ntarget_pids=[1]",
            "[taskstate]\nenabled=true\ntarget_pids=[1]",
        ] {
            assert!(parse(body).is_err());
        }
        let config = parse(
            "[pmu]\nenabled=true\nmmap_events=true\n[timeline]\nenabled=true\ntarget_pids=[1]",
        )
        .unwrap();
        assert!(config.taskstate_config.is_some());
    }

    #[test]
    fn disabled_timeline_does_not_create_runtime_context() {
        let config = parse("[timeline]\nenabled=false").unwrap();
        assert!(config.taskstate_config.is_none());
    }

    #[test]
    #[ignore = "requires explicitly authorized root/perf/BPF collection in a fresh directory"]
    fn isolated_live_components_capture_long_sleep() -> Result<()> {
        use std::io::{BufRead, Read, Write};
        use std::process::{Command, Stdio};
        let directory =
            PathBuf::from(std::env::var("TASKSTATE_TEST_DIR").context("set TASKSTATE_TEST_DIR")?);
        std::fs::create_dir(&directory).context("use a new test directory")?;
        let workload = std::env::var("TIMELINE_WORKLOAD").context("set TIMELINE_WORKLOAD")?;
        let mode = std::env::var("TASKSTATE_MODE").unwrap_or_else(|_| "longsleep".into());
        let capture = std::env::var("TASKSTATE_CAPTURE").unwrap_or_else(|_| "taskstate".into());
        anyhow::ensure!(
            ["longsleep", "runnable", "pingpong", "lifecycle"].contains(&mode.as_str()),
            "unsupported test workload"
        );
        anyhow::ensure!(
            ["baseline", "pmu", "taskstate"].contains(&capture.as_str()),
            "unsupported test capture"
        );
        let mut child = Command::new(workload)
            .args([&mode, "2", "gated"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut components = Vec::new();
        let pid = child.id();
        let result = (|| -> Result<()> {
            let mut stdout =
                std::io::BufReader::new(child.stdout.take().context("workload stdout")?);
            let mut ready = String::new();
            stdout.read_line(&mut ready)?;
            anyhow::ensure!(ready.starts_with("READY"), "workload did not become ready");
            let pmu_enabled = capture != "baseline";
            let taskstate_enabled = capture == "taskstate";
            let body = format!(
                "[common]\noutput_dir={directory:?}\n[pmu]\nenabled={pmu_enabled}\nmmap_events=true\nfreq=99\nring_buffer_total_mb=16\ncallchain_dict_region_mb=16\nmetadata_filename_ring_mb=4\nmmap_pool_mb=16\nperf_ringbuf_kb=1024\nchunk_size_kb=16\n[timeline]\nenabled={taskstate_enabled}\ntarget_pids=[{pid}]\ncapacity_mb=4\n[module]\nenabled=[]\n"
            );
            let config = DaemonConfig::from_toml(
                &toml::from_str(&body)?,
                DaemonStartOptions {
                    config_path: directory.join("test.toml"),
                    pid_file: directory.join("test.pid"),
                    foreground: true,
                    clean: false,
                    default_output_dir: directory.clone(),
                },
            )?;
            components = crate::daemon::collect_components(&config)?;
            for component in &mut components {
                component.preflight()?;
            }
            let mut ctx = StartContext::default();
            for component in &mut components {
                component.start(&mut ctx)?;
            }
            let session = ctx.pmu_session.clone();
            let from = collector::clock_ns(libc::CLOCK_REALTIME)?;
            let cpu_before = crate::daemon::timeline::taskstate::identity::process_cpu_and_rss()?;
            child
                .stdin
                .take()
                .context("workload stdin")?
                .write_all(b"x")?;
            let mut peak_rss = cpu_before.1;
            while child.try_wait()?.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(50));
                peak_rss = peak_rss
                    .max(crate::daemon::timeline::taskstate::identity::process_cpu_and_rss()?.1);
            }
            anyhow::ensure!(child.wait()?.success(), "workload failed");
            let to = collector::clock_ns(libc::CLOCK_REALTIME)?;
            let cpu_after = crate::daemon::timeline::taskstate::identity::process_cpu_and_rss()?;
            while let Some(component) = components.pop() {
                component.stop()?;
            }
            let mut output = String::new();
            stdout.read_to_string(&mut output)?;
            std::fs::write(directory.join("workload.log"), &output)?;
            let measurement = serde_json::json!({"mode": mode, "capture": capture, "pid":pid, "cpu_s":cpu_after.0 - cpu_before.0, "sampled_peak_rss_kib":peak_rss, "from_ns":from.to_string(), "to_ns":to.to_string(), "workload":output.trim()});
            std::fs::write(
                directory.join("measurement.json"),
                serde_json::to_vec_pretty(&measurement)?,
            )?;
            println!("TASKSTATE_MEASUREMENT {measurement}");
            if !taskstate_enabled {
                return Ok(());
            }
            let session = session.context("missing paired PMU session")?;
            let input = &config.taskstate_config.as_ref().unwrap().output;
            let reader = file::Reader::open(input)?;
            let records = reader.read_wallclock_window(from, to, Some(pid), None, 1000)?;
            if mode != "pingpong" {
                let expected = if mode == "runnable" {
                    file::STATE_RUNNABLE
                } else {
                    file::STATE_SLEEP
                };
                anyhow::ensure!(
                    records.iter().any(|stored| stored.record.state == expected
                        && stored.record.end_ns - stored.record.start_ns >= 10_000_000),
                    "missing expected long wait for {mode}"
                );
            }
            if mode == "longsleep" {
                anyhow::ensure!(
                    records
                        .iter()
                        .any(|stored| stored.record.state == file::STATE_SLEEP
                            && stored.record.kernel_stack[0] != 0
                            && stored.record.user_stack[0] != 0),
                    "real long S entry dual stacks were not captured"
                );
            }
            anyhow::ensure!(
                records.iter().all(|stored| stored.record.tgid == pid),
                "PID filter failed"
            );
            if mode == "lifecycle" {
                let number = |name: &str| -> Result<u32> {
                    output
                        .split_whitespace()
                        .find_map(|field| field.strip_prefix(name))
                        .context("missing lifecycle identity")?
                        .parse()
                        .context("invalid lifecycle identity")
                };
                let tid = number("thread_tid=")?;
                let child_pid = number("child_pid=")?;
                let all = reader.read_wallclock_window(from, to, None, None, 1000)?;
                anyhow::ensure!(
                    all.iter()
                        .all(|stored| stored.record.tgid == pid && stored.record.tid != child_pid),
                    "different TGID child was captured"
                );
                anyhow::ensure!(
                    records.iter().any(|stored| stored.record.tid == tid
                        && stored.record.state == file::STATE_SLEEP
                        && stored.observed.is_some()
                        && stored.record.kernel_stack[0] != 0
                        && stored.record.user_stack[0] != 0),
                    "new thread long S dual stacks were not captured"
                );
            }
            let stacks = records
                .iter()
                .filter(|stored| stored.record.state == file::STATE_SLEEP)
                .map(|stored| (stored.record.kernel_result, stored.record.user_result))
                .collect::<Vec<_>>();
            crate::daemon::timeline::export_pair(
                &session.path,
                input,
                pid,
                None,
                from,
                to,
                &directory.join("live.svg"),
            )?;
            if mode == "pingpong" {
                crate::daemon::timeline::export_pair(
                    &session.path,
                    input,
                    pid,
                    None,
                    from,
                    from + 200_000_000,
                    &directory.join("200ms.svg"),
                )?;
                anyhow::ensure!(
                    std::fs::metadata(directory.join("200ms.svg"))?.len() < 1024 * 1024,
                    "200ms SVG exceeds 1 MiB target"
                );
            }
            println!(
                "TASKSTATE_LIVE pid={pid} records={} stacks={stacks:?} header={:?} from={from} to={to} output={} workload={}",
                records.len(),
                reader.header(),
                directory.display(),
                output.trim()
            );
            Ok(())
        })();
        let _ = child.kill();
        let _ = child.wait();
        while let Some(component) = components.pop() {
            if let Err(error) = component.stop() {
                log::error!("isolated test cleanup failed: {error:#}");
            }
        }
        result
    }
}
