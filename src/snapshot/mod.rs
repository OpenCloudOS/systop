// Snapshot subcommand: capture a one-shot diagnostic snapshot of the system
// and write it as text and/or JSON to a file (or stdout).

pub mod collect;
pub mod format;

use std::io::Write;
use std::path::PathBuf;

use collect::{Snapshot, SnapshotOptions};
use format::Format;

/// Parameters for the snapshot subcommand.
pub struct RunOptions {
    /// Output base path. None = derive from default dir; "-" handled by caller.
    pub output: Option<PathBuf>,
    pub format: Format,
    pub top_n: usize,
    pub include_stacks: bool,
    /// Number of snapshots to take (>=1).
    pub repeat: u32,
    /// Seconds between repeated snapshots (also used as the sampling interval).
    pub interval: f64,
    /// Default output directory when `output` is None.
    pub default_dir: PathBuf,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            output: None,
            format: Format::Both,
            top_n: 20,
            include_stacks: false,
            repeat: 1,
            interval: 1.0,
            default_dir: PathBuf::from("/data/systop/snapshots"),
        }
    }
}

/// Entry point for `systop snapshot`.
pub fn run(opts: &RunOptions) -> anyhow::Result<()> {
    let to_stdout = matches!(&opts.output, Some(p) if p.as_os_str() == "-");

    for i in 0..opts.repeat.max(1) {
        let snap = collect::collect(&SnapshotOptions {
            top_n: opts.top_n,
            include_stacks: opts.include_stacks,
            interval_secs: opts.interval.max(0.1),
        });

        if to_stdout {
            emit_stdout(&snap, opts.format);
        } else {
            let written = emit_files(&snap, opts)?;
            for path in written {
                println!("snapshot saved: {}", path.display());
            }
        }

        // Sleep between repeats (the collect() already consumed `interval` once
        // for its two-pass sampling; add a gap only if more snapshots remain).
        if i + 1 < opts.repeat {
            std::thread::sleep(std::time::Duration::from_secs_f64(opts.interval.max(0.1)));
        }
    }
    Ok(())
}

fn emit_stdout(snap: &Snapshot, format: Format) {
    match format {
        Format::Text => print!("{}", format::to_text(snap)),
        Format::Json => println!("{}", format::to_json(snap)),
        Format::Both => {
            print!("{}", format::to_text(snap));
            println!("{}", format::to_json(snap));
        }
    }
}

/// Write the snapshot to files in the output directory; returns written paths.
fn emit_files(snap: &Snapshot, opts: &RunOptions) -> anyhow::Result<Vec<PathBuf>> {
    let (dir, stem) = match &opts.output {
        Some(p) => {
            // Explicit path: use its parent dir and file stem.
            let dir = p
                .parent()
                .map(|d| d.to_path_buf())
                .unwrap_or_else(|| opts.default_dir.clone());
            let stem = p
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| default_stem(snap));
            (dir, stem)
        }
        None => (opts.default_dir.clone(), default_stem(snap)),
    };

    std::fs::create_dir_all(&dir)?;
    let mut written = Vec::new();

    if matches!(opts.format, Format::Text | Format::Both) {
        let path = dir.join(format!("{}.txt", stem));
        let mut f = std::fs::File::create(&path)?;
        f.write_all(format::to_text(snap).as_bytes())?;
        written.push(path);
    }
    if matches!(opts.format, Format::Json | Format::Both) {
        let path = dir.join(format!("{}.json", stem));
        let mut f = std::fs::File::create(&path)?;
        f.write_all(format::to_json(snap).as_bytes())?;
        written.push(path);
    }
    Ok(written)
}

/// Default file stem: snapshot-YYYYMMDD-HHMMSS (from the snapshot timestamp).
fn default_stem(snap: &Snapshot) -> String {
    // snap.timestamp is "YYYY-MM-DD HH:MM:SS.mmm"; compact it.
    let compact: String = snap
        .timestamp
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(14)
        .collect();
    format!("snapshot-{}", compact)
}
