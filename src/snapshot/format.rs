// Snapshot rendering: human-readable text and machine-parseable JSON.

use super::collect::Snapshot;

/// Output format selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    Both,
}

impl Format {
    pub fn parse(s: &str) -> Option<Format> {
        match s.to_ascii_lowercase().as_str() {
            "text" | "txt" => Some(Format::Text),
            "json" => Some(Format::Json),
            "both" => Some(Format::Both),
            _ => None,
        }
    }
}

/// Render the snapshot as the atop-style text report.
pub fn to_text(s: &Snapshot) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str(&format!("=== systop snapshot @ {} ===\n", s.timestamp));
    out.push_str(&format!(
        "host: {}  kernel: {}/{}  up {}  load {:.2} {:.2} {:.2}\n",
        s.host, s.kernel, s.arch, s.uptime, s.load1, s.load5, s.load15
    ));

    // Pressure
    out.push_str("── PRESSURE ──────────────────────────────────────────\n");
    if let (Some(cpu), Some(mem), Some(io)) = (&s.psi_cpu, &s.psi_mem, &s.psi_io) {
        out.push_str(&format!("  cpu  some avg10={:.1}%\n", cpu.some_avg10));
        out.push_str(&format!(
            "  mem  some avg10={:.1}%  full avg10={:.1}%\n",
            mem.some_avg10, mem.full_avg10
        ));
        let io_mark = if io.full_avg10 >= 5.0 {
            "   ◀ IO stall"
        } else {
            ""
        };
        out.push_str(&format!(
            "  io   some avg10={:.1}%  full avg10={:.1}%{}\n",
            io.some_avg10, io.full_avg10, io_mark
        ));
    } else {
        out.push_str("  (PSI unavailable: kernel < 4.20 or CONFIG_PSI=n)\n");
    }

    // Memory
    out.push_str("── MEMORY ────────────────────────────────────────────\n");
    out.push_str(&format!(
        "  total {}  used {}  available {}\n",
        kb(s.mem_total_kb),
        kb(s.mem_used_kb),
        kb(s.mem_available_kb)
    ));

    // Top processes
    out.push_str("── TOP PROCESSES (by CPU) ────────────────────────────\n");
    out.push_str("  PID      COMM                  CPU%     RSS    IO_W  S\n");
    for p in &s.top_processes {
        out.push_str(&format!(
            "  {:<8} {:<20} {:>6.1}  {:>7}  {:>6}  {}\n",
            p.pid,
            truncate(&p.comm, 20),
            p.cpu_pct,
            kb(p.rss_kb),
            bytes_short(p.io_write_bytes),
            p.state,
        ));
    }

    // Cgroup alerts
    out.push_str("── CGROUPS (throttled / oom) ─────────────────────────\n");
    out.push_str(&format!(
        "  mode {}  containers {}\n",
        s.cgroup_mode, s.container_count
    ));
    if s.cgroups_alert.is_empty() {
        out.push_str("  (none throttled, no OOM)\n");
    } else {
        for c in &s.cgroups_alert {
            out.push_str(&format!(
                "  {:<24} {:<10} cpu {:>6.1}%  throttle {:>5.1}%  oom {}\n",
                truncate(&c.name, 24),
                c.runtime,
                c.cpu_pct,
                c.throttle_pct,
                c.oom_kill
            ));
        }
    }

    // D-state stacks
    if !s.dstate_stacks.is_empty() {
        out.push_str("── D-STATE STACKS ────────────────────────────────────\n");
        for d in &s.dstate_stacks {
            out.push_str(&format!(
                "  pid {} ({}):  {}\n",
                d.pid,
                d.comm,
                d.stack.join(" <- ")
            ));
        }
    }

    out.push_str("=== end snapshot ===\n");
    out
}

/// Render the snapshot as pretty JSON.
pub fn to_json(s: &Snapshot) -> String {
    serde_json::to_string_pretty(s).unwrap_or_else(|_| "{}".to_string())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        s.chars().take(max).collect()
    } else {
        s.to_string()
    }
}

/// Format a KB value into a human-readable size.
fn kb(kb: u64) -> String {
    bytes_short(kb.saturating_mul(1024))
}

/// Compact byte formatting (e.g. 1.2G, 256K).
fn bytes_short(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{}{}", bytes, UNITS[u])
    } else {
        format!("{:.1}{}", v, UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_parse() {
        assert_eq!(Format::parse("text"), Some(Format::Text));
        assert_eq!(Format::parse("JSON"), Some(Format::Json));
        assert_eq!(Format::parse("both"), Some(Format::Both));
        assert_eq!(Format::parse("xml"), None);
    }

    #[test]
    fn test_bytes_short() {
        assert_eq!(bytes_short(512), "512B");
        assert_eq!(bytes_short(2048), "2.0K");
        assert_eq!(bytes_short(1024 * 1024 * 3), "3.0M");
    }
}
