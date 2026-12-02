// Replay event markers
//
// Loads alert/event markers from external sources (trigger.log, the snapshots
// directory) and aligns them to recorded ticks on the replay timeline. The
// replay TUI overlays these on the progress bar and lets the user jump between
// them with `]` / `[`.

use std::path::Path;

/// Kind of marker, used for coloring/labeling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    Trigger,
    Snapshot,
}

/// Severity of a trigger marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerSeverity {
    Warn,
    Crit,
}

/// A single event marker aligned to the replay timeline.
#[derive(Debug, Clone)]
pub struct ReplayMarker {
    /// Wall-clock timestamp in unix milliseconds.
    pub timestamp_ms: u64,
    pub kind: MarkerKind,
    pub severity: Option<MarkerSeverity>,
    /// Short human label, e.g. "sched_delay pid=4821" or "snapshot".
    pub label: String,
}

/// A loaded, time-sorted set of replay markers.
#[derive(Debug, Default)]
pub struct MarkerSet {
    /// Sorted by timestamp_ms ascending.
    pub markers: Vec<ReplayMarker>,
}

impl MarkerSet {
    pub fn is_empty(&self) -> bool {
        self.markers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.markers.len()
    }

    /// Load markers from a trigger.log file and/or a snapshots directory.
    /// Missing/unreadable sources are silently skipped.
    pub fn load(trigger_log: Option<&Path>, snapshots_dir: Option<&Path>) -> Self {
        let mut markers = Vec::new();
        if let Some(path) = trigger_log {
            markers.extend(parse_trigger_log(path));
        }
        if let Some(dir) = snapshots_dir {
            markers.extend(parse_snapshots_dir(dir));
        }
        markers.sort_by_key(|m| m.timestamp_ms);
        Self { markers }
    }

    /// First marker with timestamp strictly greater than `ts_ms`.
    pub fn next_after(&self, ts_ms: u64) -> Option<&ReplayMarker> {
        self.markers.iter().find(|m| m.timestamp_ms > ts_ms)
    }

    /// Last marker with timestamp strictly less than `ts_ms`.
    pub fn prev_before(&self, ts_ms: u64) -> Option<&ReplayMarker> {
        self.markers.iter().rev().find(|m| m.timestamp_ms < ts_ms)
    }

    /// Markers whose timestamp is within `tolerance_ms` of `ts_ms` (for the
    /// "current tick" annotation in the status bar).
    pub fn at(&self, ts_ms: u64, tolerance_ms: u64) -> Vec<&ReplayMarker> {
        self.markers
            .iter()
            .filter(|m| m.timestamp_ms.abs_diff(ts_ms) <= tolerance_ms)
            .collect()
    }
}

/// Parse a trigger.log file. Each line looks like:
///   [2026-03-13 11:45:23.456] WARN sched_delay: pid=1234 ...
/// or "CRIT" / "Trigger" severity tokens.
fn parse_trigger_log(path: &Path) -> Vec<ReplayMarker> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for line in content.lines() {
        if let Some(marker) = parse_trigger_line(line) {
            out.push(marker);
        }
    }
    out
}

/// Parse one trigger.log line into a marker (None if it doesn't match).
fn parse_trigger_line(line: &str) -> Option<ReplayMarker> {
    // Expect "[<timestamp>] <SEV> <rule>: <fields>"
    let line = line.trim();
    if !line.starts_with('[') {
        return None;
    }
    let close = line.find(']')?;
    let ts_str = &line[1..close];
    let rest = line[close + 1..].trim();

    let timestamp_ms = parse_wall_clock_ms(ts_str)?;

    let mut parts = rest.splitn(2, ' ');
    let sev_tok = parts.next().unwrap_or("");
    let tail = parts.next().unwrap_or("");
    let severity = match sev_tok {
        "CRIT" => Some(MarkerSeverity::Crit),
        "WARN" | "Trigger" => Some(MarkerSeverity::Warn),
        _ => None,
    };

    // rule name is the token up to ':'
    let rule = tail.split(':').next().unwrap_or("event").trim();
    // first field after the colon for a compact label
    let first_field = tail
        .split(':')
        .nth(1)
        .and_then(|f| f.split_whitespace().next())
        .unwrap_or("");
    let label = if first_field.is_empty() {
        rule.to_string()
    } else {
        format!("{} {}", rule, first_field)
    };

    Some(ReplayMarker {
        timestamp_ms,
        kind: MarkerKind::Trigger,
        severity,
        label,
    })
}

/// Parse snapshot files in a directory. Snapshot filenames are
/// `snapshot-YYYYMMDDHHMMSS.{txt,json}`; the embedded timestamp is the marker.
fn parse_snapshots_dir(dir: &Path) -> Vec<ReplayMarker> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let stem = match name.strip_prefix("snapshot-") {
            Some(s) => s,
            None => continue,
        };
        // Take the leading 14 digits (YYYYMMDDHHMMSS).
        let digits: String = stem.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() < 14 {
            continue;
        }
        let key = digits[..14].to_string();
        if !seen.insert(key.clone()) {
            continue; // dedup .txt + .json for the same snapshot
        }
        if let Some(ts) = parse_compact_ms(&key) {
            out.push(ReplayMarker {
                timestamp_ms: ts,
                kind: MarkerKind::Snapshot,
                severity: None,
                label: "snapshot".to_string(),
            });
        }
    }
    out
}

/// Parse "YYYY-MM-DD HH:MM:SS" or "...SS.mmm" into unix millis (local time).
fn parse_wall_clock_ms(s: &str) -> Option<u64> {
    use chrono::{Local, NaiveDateTime, TimeZone};
    let s = s.trim();
    // Try with milliseconds, then without.
    let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.3f")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S"))
        .ok()?;
    let dt = Local.from_local_datetime(&naive).single()?;
    Some(dt.timestamp_millis() as u64)
}

/// Parse a compact "YYYYMMDDHHMMSS" string into unix millis (local time).
fn parse_compact_ms(s: &str) -> Option<u64> {
    use chrono::{Local, NaiveDateTime, TimeZone};
    let naive = NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S").ok()?;
    let dt = Local.from_local_datetime(&naive).single()?;
    Some(dt.timestamp_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_trigger_line_crit() {
        let line = "[2026-03-13 11:45:23.456] CRIT long_vmexit: pid=12345 vcpu=3 duration=102ms";
        let m = parse_trigger_line(line).expect("should parse");
        assert_eq!(m.kind, MarkerKind::Trigger);
        assert_eq!(m.severity, Some(MarkerSeverity::Crit));
        assert_eq!(m.label, "long_vmexit pid=12345");
    }

    #[test]
    fn test_parse_trigger_line_warn() {
        let line = "[2026-03-13 11:45:23] WARN sched_delay: pid=1234 comm=\"nginx\"";
        let m = parse_trigger_line(line).expect("should parse");
        assert_eq!(m.severity, Some(MarkerSeverity::Warn));
        assert_eq!(m.label, "sched_delay pid=1234");
    }

    #[test]
    fn test_parse_trigger_line_garbage() {
        assert!(parse_trigger_line("not a trigger line").is_none());
        assert!(parse_trigger_line("").is_none());
    }

    #[test]
    fn test_markerset_navigation() {
        let mut ms = MarkerSet::default();
        ms.markers = vec![
            ReplayMarker {
                timestamp_ms: 100,
                kind: MarkerKind::Trigger,
                severity: Some(MarkerSeverity::Warn),
                label: "a".into(),
            },
            ReplayMarker {
                timestamp_ms: 200,
                kind: MarkerKind::Snapshot,
                severity: None,
                label: "b".into(),
            },
            ReplayMarker {
                timestamp_ms: 300,
                kind: MarkerKind::Trigger,
                severity: Some(MarkerSeverity::Crit),
                label: "c".into(),
            },
        ];
        assert_eq!(ms.next_after(150).unwrap().timestamp_ms, 200);
        assert_eq!(ms.prev_before(250).unwrap().timestamp_ms, 200);
        assert!(ms.next_after(300).is_none());
        assert!(ms.prev_before(100).is_none());
        assert_eq!(ms.at(205, 10).len(), 1);
    }
}
