pub mod taskstate;

mod query;
mod svg;
mod svg_ui;

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result};

/// Upper bound on sample slots / events kept for one timeline report.
pub(super) const MAX_SLOTS: usize = 250_000;

/// Upper bound on lanes in the generated SVG.
pub(super) const MAX_LANES: usize = 4096;

/// Timestamps beyond 2^53 lose integer precision in SVG/JS payloads.
pub(super) const TIME_EXACT_LIMIT_NS: u64 = 1u64 << 53;

#[cfg(test)]
pub fn export(
    pmu_path: &Path,
    pid: u32,
    tid: Option<u32>,
    from: Option<u64>,
    to: Option<u64>,
    output: &Path,
) -> Result<()> {
    if let Ok(output_metadata) = std::fs::metadata(output) {
        let input_metadata = std::fs::metadata(pmu_path)?;
        if (input_metadata.dev(), input_metadata.ino())
            == (output_metadata.dev(), output_metadata.ino())
        {
            anyhow::bail!("timeline output must not alias its .pmu input");
        }
    }
    let timeline = query::load(pmu_path, pid, tid, from, to)?;
    write_document(&timeline, output)
}

pub fn export_pair(
    pmu_path: &Path,
    taskstate_path: &Path,
    pid: u32,
    tid: Option<u32>,
    from: u64,
    to: u64,
    output: &Path,
) -> Result<()> {
    if let Ok(output_metadata) = std::fs::metadata(output) {
        for input in [pmu_path, taskstate_path] {
            let metadata = std::fs::metadata(input)?;
            anyhow::ensure!(
                (metadata.dev(), metadata.ino()) != (output_metadata.dev(), output_metadata.ino()),
                "timeline output must not alias either input"
            );
        }
    }
    let timeline = query::load_sparse(pmu_path, taskstate_path, pid, tid, from, to)?;
    write_document(&timeline, output)
}

fn write_document(timeline: &query::Timeline, output: &Path) -> Result<()> {
    let document = svg::render(timeline)?;
    anyhow::ensure!(
        document.len() <= 64 * 1024 * 1024,
        "timeline SVG exceeds 64 MiB; narrow the time window or select --tid"
    );
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(output)
        .with_context(|| {
            format!(
                "failed to create {} (output must not already exist)",
                output.display()
            )
        })?;
    file.write_all(document.as_bytes())
        .with_context(|| format!("failed to write {}", output.display()))
}
