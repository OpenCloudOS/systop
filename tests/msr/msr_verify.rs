// Verification harness: replicate `systop msr`'s exact collection path
// (MsrCollector::collect -> summary) and print system-wide metrics as
// CSV lines, so they can be diffed against `perf stat`.
//
// Usage: msr_verify [iterations]   (default 60, ~1s per iteration)
use std::io::Write;
use std::thread::sleep;
use std::time::Duration;

use systop::top::msr::collector::MsrCollector;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let iters: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);

    let mut c = MsrCollector::new();
    let mut out = std::io::stdout().lock();
    writeln!(
        out,
        "iter,source,active_cpus,ipc,llc_miss_pct,branch_miss_pct,fe_bound_pct,be_bound_pct"
    )?;

    // Accumulate per-iteration windows (each ~1s) so the mean approximates
    // the 60s system-wide SUM/SUM that `perf stat -a` reports.
    let mut ipc = 0.0;
    let mut llc = 0.0;
    let mut br = 0.0;
    let mut fe = 0.0;
    let mut be = 0.0;
    let mut n = 0usize;

    for i in 0..iters {
        sleep(Duration::from_millis(1000));
        c.collect()?;
        let s = &c.summary;
        if s.active_cpus == 0 {
            continue;
        }
        writeln!(
            out,
            "{},{},{},{:.6},{:.6},{:.6},{:.6},{:.6}",
            i,
            c.source.label(),
            s.active_cpus,
            s.avg_ipc,
            s.avg_llc_miss_rate,
            s.avg_branch_miss_rate,
            s.avg_stalled_frontend_pct,
            s.avg_stalled_backend_pct,
        )?;
        ipc += s.avg_ipc;
        llc += s.avg_llc_miss_rate;
        br += s.avg_branch_miss_rate;
        fe += s.avg_stalled_frontend_pct;
        be += s.avg_stalled_backend_pct;
        n += 1;
    }

    if n > 0 {
        writeln!(
            out,
            "MEAN,{},{},{:.6},{:.6},{:.6},{:.6},{:.6}",
            c.source.label(),
            n,
            ipc / n as f64,
            llc / n as f64,
            br / n as f64,
            fe / n as f64,
            be / n as f64,
        )?;
    }
    Ok(())
}
