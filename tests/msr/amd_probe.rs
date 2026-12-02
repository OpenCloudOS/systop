// Validation probe: exercises systop's REAL MsrCollector (same code path as
// the TUI) and prints the derived FE%/BE%/IPC so it can be cross-checked
// against `perf stat` using the identical raw events + vendor L1 formula.
// Vendor-agnostic: picks Intel or AMD branch via detect_cpu_model().
//
// Usage: amd_probe <seconds>

use std::time::Duration;

use systop::top::msr::collector::MsrCollector;

fn main() {
    let secs: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);

    let mut c = MsrCollector::new();
    if let Err(e) = c.collect() {
        eprintln!("collect#1 error: {e}");
    }
    std::thread::sleep(Duration::from_secs(secs));
    if let Err(e) = c.collect() {
        eprintln!("collect#2 error: {e}");
        std::process::exit(1);
    }

    let s = &c.summary;
    eprintln!(
        "source={:?} vendor_supported={} active_cpus={}/{}",
        c.source, s.stalled_supported, s.active_cpus, s.total_cpus
    );
    println!("IPC={:.4}", s.avg_ipc);
    println!("FE%={:.4}", s.avg_stalled_frontend_pct);
    println!("BE%={:.4}", s.avg_stalled_backend_pct);
}
