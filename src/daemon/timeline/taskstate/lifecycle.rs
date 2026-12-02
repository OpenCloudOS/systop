// Single-file lifecycle for `.taskstate` recordings.
//
// A `.taskstate` file is a fixed-size ring of 64-byte-multiple slots: writing
// past `capacity` wraps and overwrites the oldest record. Long-running hosts
// must therefore keep exactly ONE such file, otherwise every daemon restart
// adds another full `capacity_mb` file and disk usage grows without bound.
//
// This module decides which file this run should use, cleans up every other
// `timeline-*.taskstate` segment, and recognises the one recoverable error
// that requires rebuilding the ring (boot/PMU/capacity identity mismatch).
// `plan_lifecycle` is a pure function so `daemon dryrun` can report the exact
// decision without touching the filesystem.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::file::{Reader, SLOT_SIZE_V2};

/// Prefix/suffix of timeline segment files. Kept in sync with
/// `util::clean_output_dir`, `main::find_latest_stamped_file` and
/// `taskstate::config::resolve`.
pub const SEGMENT_PREFIX: &str = "timeline-";
pub const SEGMENT_SUFFIX: &str = ".taskstate";

/// Exact error text emitted by `Writer::create_v2` when an existing ring's
/// `Identity` (boot_id + PMU Pairing) or size no longer matches this run.
/// Only this error is safe to auto-heal; v1 read-only, unpublished-overwrite
/// and permission/header-corruption errors must propagate as before.
pub const INCOMPATIBLE_REUSE_ERROR: &str = "taskstate file boot, PMU pairing or capacity mismatch";

/// One candidate segment on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub path: PathBuf,
    pub size: u64,
    pub modified: SystemTime,
}

/// Whether this run reuses an existing ring or creates a fresh one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReuseDecision {
    ReuseExisting(PathBuf),
    CreateNew(PathBuf),
}

impl ReuseDecision {
    pub fn path(&self) -> &Path {
        match self {
            Self::ReuseExisting(path) | Self::CreateNew(path) => path,
        }
    }

    pub fn is_reuse(&self) -> bool {
        matches!(self, Self::ReuseExisting(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecyclePlan {
    pub decision: ReuseDecision,
    /// Segments to delete (all candidates except the chosen one).
    pub delete_paths: Vec<PathBuf>,
    pub existing_count: usize,
    pub existing_bytes: u64,
    /// Hard disk ceiling for timeline data: one `capacity_mb` file.
    pub ceiling_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub deleted: usize,
    pub freed_bytes: u64,
    pub failures: usize,
}

/// Read-only scan of `dir` for timeline segments.
///
/// Non-recursive, ordinary files only: symbolic links, directories and
/// hard-linked files are skipped, matching `check_file`'s safety rules.
/// Other components' outputs (`.pmu`, `.dat`, logs) are never considered.
/// A missing or unreadable directory simply yields no segments; startup must
/// not fail because of cleanup bookkeeping.
pub fn scan_segments(dir: &Path) -> Vec<Segment> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut segments = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(SEGMENT_PREFIX) || !name.ends_with(SEGMENT_SUFFIX) {
            continue;
        }
        // `symlink_metadata` deliberately does not follow symlinks.
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.nlink() != 1 {
            continue;
        }
        segments.push(Segment {
            path,
            size: meta.len(),
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        });
    }
    // Newest first, matching `find_latest_stamped_file`'s mtime ordering.
    // Path is a deterministic tie-breaker when two files share an mtime.
    segments.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    segments
}

/// Pure decision: reuse the newest existing segment, delete the rest, or
/// create the freshly stamped path when no segment exists.
pub fn plan_lifecycle(
    segments: &[Segment],
    stub_path: &Path,
    capacity_bytes: u64,
) -> LifecyclePlan {
    let existing_count = segments.len();
    let existing_bytes = segments.iter().map(|s| s.size).sum();
    let (decision, delete_paths) = match segments.first() {
        Some(newest) => (
            ReuseDecision::ReuseExisting(newest.path.clone()),
            segments[1..].iter().map(|s| s.path.clone()).collect(),
        ),
        None => (
            ReuseDecision::CreateNew(stub_path.to_path_buf()),
            Vec::new(),
        ),
    };
    LifecyclePlan {
        decision,
        delete_paths,
        existing_count,
        existing_bytes,
        ceiling_bytes: capacity_bytes,
    }
}

/// Convenience wrapper used by both dryrun (report only) and real startup.
pub fn plan_for(dir: &Path, stub_path: &Path, capacity_bytes: u64) -> LifecyclePlan {
    plan_lifecycle(&scan_segments(dir), stub_path, capacity_bytes)
}

fn segment_size(path: &Path) -> u64 {
    fs::symlink_metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Delete all segments except the chosen one.
///
/// `apply = false` reports the plan without deleting anything (dryrun).
/// Deletion failures are logged and counted but never abort startup: a stale
/// extra file is less harmful than refusing to collect.
pub fn enforce(plan: &LifecyclePlan, apply: bool) -> CleanupReport {
    let mut report = CleanupReport::default();
    if !apply {
        return report;
    }
    for path in &plan.delete_paths {
        let size = segment_size(path);
        match fs::remove_file(path) {
            Ok(()) => {
                report.deleted += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(size);
                log::info!(
                    "timeline: removed legacy segment {} ({} bytes, reason=legacy)",
                    path.display(),
                    size
                );
            }
            Err(error) => {
                report.failures += 1;
                log::warn!(
                    "timeline: failed to remove legacy segment {}: {error}",
                    path.display()
                );
            }
        }
    }
    if !plan.delete_paths.is_empty() {
        log::info!(
            "timeline: single-file cleanup scanned={} deleted={} failed={} freed={} bytes, keeping {}",
            plan.existing_count,
            report.deleted,
            report.failures,
            report.freed_bytes,
            plan.decision.path().display()
        );
    }
    report
}

/// Number of records retained in an existing ring, for the rebuild log.
pub fn retained_records(path: &Path) -> Option<u64> {
    let reader = Reader::open(path).ok()?;
    Some(reader.header().retained())
}

/// True only for the recoverable identity/size mismatch.
pub fn is_incompatible_reuse_error(error: &io::Error) -> bool {
    error.kind() == ErrorKind::InvalidData && error.to_string() == INCOMPATIBLE_REUSE_ERROR
}

/// Drop an incompatible ring and recreate it at the same path with the new
/// identity. Called at the `create_v2` boundary, before any worker thread or
/// BPF map depends on the writer.
///
/// Returns the number of records discarded, or `None` when the old header
/// could not be read. All other I/O errors propagate to the caller.
pub fn rebuild_incompatible(
    path: &Path,
    size: u64,
    identity: super::file::Identity,
) -> io::Result<(super::file::Writer, Option<u64>)> {
    let discarded = retained_records(path);
    log::warn!(
        "timeline: incompatible ring {} (reason=incompatible, discarded_records={}); rebuilding",
        path.display(),
        discarded.unwrap_or(0)
    );
    fs::remove_file(path)?;
    let writer = super::file::Writer::create_v2(path, size, identity)?;
    log::info!(
        "timeline: rebuilt ring {} (capacity={} bytes, slot={} bytes)",
        path.display(),
        size,
        SLOT_SIZE_V2
    );
    Ok((writer, discarded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn touch(dir: &Path, name: &str, size: usize, age_secs: u64) -> PathBuf {
        let path = dir.join(name);
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&vec![0u8; size]).unwrap();
        let mtime = SystemTime::now() - std::time::Duration::from_secs(age_secs);
        // Set mtime via utimensat-free approach: filetime-less std has no
        // setter, so use libc directly.
        let ts = libc::timespec {
            tv_sec: mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            tv_nsec: 0,
        };
        unsafe {
            let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
            libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [ts, ts].as_ptr(), 0);
        }
        path
    }

    #[test]
    fn empty_directory_creates_new_stamped_file() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("timeline-20261107-120000.taskstate");
        let plan = plan_for(dir.path(), &stub, 64 * 1024 * 1024);
        assert_eq!(plan.decision, ReuseDecision::CreateNew(stub.clone()));
        assert!(plan.delete_paths.is_empty());
        assert_eq!(plan.existing_count, 0);
        assert_eq!(plan.ceiling_bytes, 64 * 1024 * 1024);
        assert_eq!(enforce(&plan, false), CleanupReport::default());
    }

    #[test]
    fn reuses_newest_and_deletes_older_segments() {
        let dir = tempfile::tempdir().unwrap();
        let old = touch(dir.path(), "timeline-20261101-010000.taskstate", 1024, 3600);
        let mid = touch(dir.path(), "timeline-20261105-010000.taskstate", 2048, 1800);
        let new = touch(dir.path(), "timeline-20261107-010000.taskstate", 4096, 10);
        touch(dir.path(), "pmu-20261107-010000.pmu", 99, 1);
        touch(dir.path(), "systop-20261107-010000.dat", 99, 1);
        touch(dir.path(), "trigger.log", 99, 1);
        let stub = dir.path().join("timeline-20261107-120000.taskstate");

        let scanned = scan_segments(dir.path());
        assert_eq!(scanned.len(), 3, "other components' files must be ignored");
        let plan = plan_lifecycle(&scanned, &stub, 4096);
        assert_eq!(plan.decision, ReuseDecision::ReuseExisting(new.clone()));
        assert_eq!(plan.existing_count, 3);
        assert_eq!(plan.existing_bytes, 1024 + 2048 + 4096);
        assert_eq!(plan.delete_paths.len(), 2);
        assert!(plan.delete_paths.contains(&old));
        assert!(plan.delete_paths.contains(&mid));
        assert!(!plan.delete_paths.contains(&new));

        // dryrun must not delete anything.
        assert_eq!(enforce(&plan, false), CleanupReport::default());
        assert!(new.exists() && old.exists() && mid.exists());

        let report = enforce(&plan, true);
        assert_eq!(report.deleted, 2);
        assert_eq!(report.freed_bytes, 1024 + 2048);
        assert_eq!(report.failures, 0);
        assert!(new.exists(), "the reused ring must survive");
        assert!(!old.exists() && !mid.exists());
        assert!(dir.path().join("pmu-20261107-010000.pmu").exists());
        assert!(dir.path().join("trigger.log").exists());
    }

    #[test]
    fn symlink_directory_and_hardlink_are_not_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let real = touch(dir.path(), "timeline-20261107-010000.taskstate", 512, 5);
        let link = dir.path().join("timeline-link.taskstate");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let hard = dir.path().join("timeline-hard.taskstate");
        fs::hard_link(&real, &hard).unwrap();
        fs::create_dir(dir.path().join("timeline-dir.taskstate")).unwrap();

        let scanned = scan_segments(dir.path());
        // The real file itself has nlink == 2 once hard-linked, so it is also
        // excluded: this is the conservative behaviour required by check_file.
        assert!(scanned.is_empty(), "{scanned:?}");
        assert!(link.exists() && hard.exists() && real.exists());
    }

    #[test]
    fn only_the_incompatible_error_is_recoverable() {
        assert!(is_incompatible_reuse_error(&io::Error::new(
            ErrorKind::InvalidData,
            INCOMPATIBLE_REUSE_ERROR
        )));
        for text in [
            "taskstate v1 is read-only; choose a new path for v2 collection",
            "unpublished write overwrote retained taskstate data; cannot safely recover",
            "unsupported taskstate file magic",
            "taskstate path must be a regular, non-hardlinked file",
        ] {
            assert!(!is_incompatible_reuse_error(&io::Error::new(
                ErrorKind::InvalidData,
                text
            )));
        }
        assert!(!is_incompatible_reuse_error(&io::Error::new(
            ErrorKind::PermissionDenied,
            INCOMPATIBLE_REUSE_ERROR
        )));
    }

    #[test]
    fn delete_failure_is_counted_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("timeline-20261101-010000.taskstate");
        let plan = LifecyclePlan {
            decision: ReuseDecision::CreateNew(
                dir.path().join("timeline-20261107-120000.taskstate"),
            ),
            delete_paths: vec![stale.clone()],
            existing_count: 1,
            existing_bytes: 0,
            ceiling_bytes: 64 * 1024 * 1024,
        };
        let report = enforce(&plan, true);
        assert_eq!(report.deleted, 0);
        assert_eq!(report.failures, 1);
        assert!(!stale.exists());
    }

    #[test]
    fn missing_directory_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent");
        let stub = missing.join("timeline-20261107-120000.taskstate");
        let plan = plan_for(&missing, &stub, 1024);
        assert!(!plan.decision.is_reuse());
        assert_eq!(plan.existing_count, 0);
    }

    // ---- Real-file tests: prove the reused ring keeps writing and that a
    // rebuilt (incompatible) ring still accepts a new session. ----

    use crate::daemon::timeline::taskstate::file::{
        Identity, LossCounts, ObservedIdentity, Pairing, Record, SOURCE_PROC, Writer,
    };

    fn test_identity(boot: u8) -> Identity {
        Identity {
            boot_id: [boot; 16],
            pairing: Pairing {
                pmu_creation_ns: 12,
                pmu_version: 13,
                pmu_file_size: 1_000_000,
                pmu_ring_stride: 100_000,
                pmu_num_nodes: 2,
                pmu_sample_type: 7,
            },
        }
    }

    fn ring_size(capacity: u64) -> u64 {
        4096 + capacity.div_ceil(128) * 32 + capacity * SLOT_SIZE_V2
    }

    fn waiting(start_ns: u64) -> Record {
        Record {
            start_ns,
            end_ns: start_ns + 1,
            tgid: 1,
            tid: 1,
            state: 1,
            ..Default::default()
        }
    }

    fn observed() -> ObservedIdentity {
        ObservedIdentity {
            thread_generation: 1,
            process_generation: 1,
            start_ticks: 0,
            confirmed_ns: 1,
            source: SOURCE_PROC,
            flags: 0,
        }
    }

    #[test]
    fn reused_ring_continues_write_seq_and_wraps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timeline-20261107-010000.taskstate");
        let size = ring_size(3);

        // First session: 2 records.
        let mut writer = Writer::create_v2(&path, size, test_identity(1)).unwrap();
        writer.begin_session(100_000, 1, 100).unwrap();
        writer.append_observed(&waiting(1), observed()).unwrap();
        writer.append_observed(&waiting(2), observed()).unwrap();
        writer.finish(LossCounts::default()).unwrap();
        drop(writer);

        // Single-file decision must reuse exactly this file.
        let stub = dir.path().join("timeline-20261107-120000.taskstate");
        let plan = plan_for(dir.path(), &stub, size);
        assert_eq!(plan.decision, ReuseDecision::ReuseExisting(path.clone()));
        assert!(plan.delete_paths.is_empty());
        assert_eq!(enforce(&plan, true).deleted, 0);

        // Second session on the same path with the SAME identity: write_seq
        // continues; after 4 more records the ring has wrapped.
        let mut writer = Writer::create_v2(&path, size, test_identity(1)).unwrap();
        writer.begin_session(200_000, 2, 100).unwrap();
        for n in 3..=6 {
            writer.append_observed(&waiting(n), observed()).unwrap();
        }
        writer.finish(LossCounts::default()).unwrap();
        drop(writer);

        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header().write_seq, 6);
        assert_eq!(reader.header().overwritten, 3);
        assert_eq!(reader.header().unclean_sessions, 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert_eq!(
            scan_segments(dir.path()).len(),
            1,
            "no extra segment created"
        );
    }

    #[test]
    fn incompatible_ring_is_rebuilt_and_keeps_collecting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timeline-20261107-010000.taskstate");
        let size = ring_size(3);

        let mut writer = Writer::create_v2(&path, size, test_identity(1)).unwrap();
        writer.begin_session(100_000, 1, 100).unwrap();
        writer.append_observed(&waiting(1), observed()).unwrap();
        writer.append_observed(&waiting(2), observed()).unwrap();
        writer.finish(LossCounts::default()).unwrap();
        drop(writer);

        // A changed boot_id (machine reboot) makes the existing ring
        // incompatible — exactly the error the collector auto-heals.
        let new_identity = test_identity(2);
        let err = match Writer::create_v2(&path, size, new_identity) {
            Ok(_) => panic!("changed boot_id must be rejected"),
            Err(error) => error,
        };
        assert!(is_incompatible_reuse_error(&err), "{err}");
        assert_eq!(retained_records(&path), Some(2));

        let (mut rebuilt, discarded) = rebuild_incompatible(&path, size, new_identity).unwrap();
        assert_eq!(discarded, Some(2));
        rebuilt.begin_session(300_000, 3, 100).unwrap();
        rebuilt.append_observed(&waiting(10), observed()).unwrap();
        rebuilt.finish(LossCounts::default()).unwrap();
        drop(rebuilt);

        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header().identity, new_identity);
        assert_eq!(reader.header().write_seq, 1, "fresh ring starts at 1");
        assert_eq!(reader.header().overwritten, 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert_eq!(scan_segments(dir.path()).len(), 1, "rebuild adds no file");
    }
}
