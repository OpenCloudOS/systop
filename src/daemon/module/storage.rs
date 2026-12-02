// Rotating file storage management
//
// Handles file rotation by size and count, manages disk space
// for daemon mode data files.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::super::writer::SyscallFileWriter;

/// Configuration for rotating storage
#[derive(Debug, Clone)]
pub struct StorageConfig {
    /// Output directory
    pub output_dir: PathBuf,
    /// File name prefix (e.g. "systop")
    pub prefix: String,
    /// File extension (e.g. "dat")
    pub extension: String,
    /// Time-based rotation interval in seconds (0 = disabled).
    /// When set, a new file is created every `rotate_interval_sec` seconds
    /// regardless of file size.
    pub rotate_interval_sec: u64,
    /// Maximum file age in seconds (0 = disabled).
    /// Files older than this are automatically deleted.
    pub max_age_sec: u64,
    /// Maximum combined size of the data files in bytes (0 = disabled).
    ///
    /// When the directory grows past this, the oldest files are deleted until
    /// it fits again. This is the space-domain counterpart of `max_age_sec`:
    /// whichever limit bites first wins.
    ///
    /// The check runs on rotation, so this bounds the *settled* footprint —
    /// the file currently being written can carry the directory above the
    /// budget until the next rotation. Budget several rotations' worth of
    /// data, otherwise each file is deleted as soon as it is completed.
    pub max_total_bytes: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            output_dir: PathBuf::from("/var/log/systop"),
            prefix: "systop".to_string(),
            extension: "dat".to_string(),
            rotate_interval_sec: 0,
            max_age_sec: 0,
            max_total_bytes: 0,
        }
    }
}

/// Manages rotating file storage for daemon data
pub struct RotatingStorage {
    config: StorageConfig,
    /// Current active file path
    current_file: PathBuf,
    /// Current file writer (uses buffered write(2) syscalls)
    writer: Option<SyscallFileWriter>,
    /// Current file size in bytes
    current_size: u64,
    /// File index counter
    file_index: u32,
    /// Timestamp when the current file was created (for time-based rotation)
    current_file_created: std::time::Instant,
}

impl RotatingStorage {
    /// Create a new RotatingStorage with the given config
    pub fn new(config: StorageConfig) -> Result<Self> {
        // Ensure output directory exists
        fs::create_dir_all(&config.output_dir)
            .with_context(|| format!("failed to create output dir: {:?}", config.output_dir))?;

        let mut storage = Self {
            config,
            current_file: PathBuf::new(),
            writer: None,
            current_size: 0,
            file_index: 0,
            current_file_created: std::time::Instant::now(),
        };

        storage.rotate()?;
        Ok(storage)
    }

    /// Get the current file path
    pub fn current_path(&self) -> &Path {
        &self.current_file
    }

    /// Get a mutable reference to the writer
    pub fn writer(&mut self) -> Option<&mut SyscallFileWriter> {
        self.writer.as_mut()
    }

    /// Whether the time-based rotation interval has elapsed.
    ///
    /// Kept separate from [`RotatingStorage::maybe_rotate_by_time`] so a
    /// caller can finalise whatever it is writing — e.g. flush a compression
    /// block — *before* the file is switched. Blocks must never straddle a
    /// file boundary, otherwise the reader cannot parse them.
    pub fn should_rotate_by_time(&self) -> bool {
        self.config.rotate_interval_sec > 0
            && self.current_file_created.elapsed().as_secs() >= self.config.rotate_interval_sec
    }

    /// Check if time-based rotation is needed and rotate if so.
    /// Returns true if rotation occurred.
    pub fn maybe_rotate_by_time(&mut self) -> Result<bool> {
        if self.config.rotate_interval_sec > 0 {
            let elapsed = self.current_file_created.elapsed().as_secs();
            if elapsed >= self.config.rotate_interval_sec {
                self.rotate()?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Write data, rotating if needed
    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        if let Some(ref mut writer) = self.writer {
            writer.write(data).context("failed to write data")?;
            self.current_size += data.len() as u64;
        }

        Ok(())
    }

    /// Flush the current writer
    pub fn flush(&mut self) -> Result<()> {
        if let Some(ref mut writer) = self.writer {
            writer.flush().context("failed to flush writer")?;
        }
        Ok(())
    }

    /// Flush buffer + fsync to ensure data is persisted to disk.
    /// Should be called on daemon shutdown to guarantee durability.
    pub fn sync_all(&mut self) -> Result<()> {
        if let Some(ref mut writer) = self.writer {
            writer.sync_all().context("failed to sync writer")?;
        }
        Ok(())
    }

    /// Rotate to a new file
    pub fn rotate(&mut self) -> Result<()> {
        // Flush and close current writer
        if let Some(ref mut writer) = self.writer {
            let _ = writer.flush();
        }
        self.writer = None;

        // Generate new file name with timestamp
        let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let filename = format!(
            "{}-{}.{}",
            self.config.prefix, timestamp, self.config.extension
        );
        self.current_file = self.config.output_dir.join(&filename);

        // Open new file using SyscallFileWriter
        let writer = SyscallFileWriter::create(&self.current_file)?;
        self.writer = Some(writer);
        self.current_size = 0;
        self.file_index += 1;
        self.current_file_created = std::time::Instant::now();

        // Enforce the retention limits (age, then total size)
        self.cleanup_old_files()?;

        log::info!("Rotated to new file: {:?}", self.current_file);
        Ok(())
    }

    /// Enforce retention: drop files older than `max_age_sec`, then drop the
    /// oldest remaining ones until the directory fits `max_total_bytes`.
    ///
    /// Both limits are opt-in (0 = disabled) and independent; age runs first
    /// so the size pass only ever has to consider files worth keeping.
    fn cleanup_old_files(&self) -> Result<()> {
        let mut files: Vec<PathBuf> = Vec::new();

        if let Ok(entries) = fs::read_dir(&self.config.output_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && name.starts_with(&self.config.prefix)
                    && name.ends_with(&format!(".{}", self.config.extension))
                {
                    files.push(path);
                }
            }
        }

        // Sort by name (timestamp-based names sort chronologically)
        files.sort();

        // Age-based cleanup: remove files older than max_age_sec
        if self.config.max_age_sec > 0 {
            let now = std::time::SystemTime::now();
            let max_age = std::time::Duration::from_secs(self.config.max_age_sec);
            files.retain(|path| {
                if path == &self.current_file {
                    return true; // Never remove current file
                }
                if let Ok(metadata) = fs::metadata(path)
                    && let Ok(modified) = metadata.modified()
                    && let Ok(age) = now.duration_since(modified)
                    && age > max_age
                {
                    log::info!("Removing expired data file (age {:?}): {:?}", age, path);
                    let _ = fs::remove_file(path);
                    return false;
                }
                true
            });
        }

        // Size-based cleanup: evict oldest-first until the total fits.
        //
        // `files` is sorted by name, and names embed the creation timestamp,
        // so front-to-back is oldest-to-newest. Names are preferred over
        // mtime here because mtime can be rewritten by an operator copying
        // files around, while the name records when the daemon opened it.
        if self.config.max_total_bytes > 0 {
            let sized: Vec<(&PathBuf, u64)> = files
                .iter()
                // A file can vanish underneath us (operator `rm`, or a stale
                // directory entry); treat an unreadable size as zero rather
                // than aborting the whole cleanup.
                .map(|p| (p, fs::metadata(p).map(|m| m.len()).unwrap_or(0)))
                .collect();
            let mut total: u64 = sized.iter().map(|(_, n)| *n).sum();

            let mut evicted = 0usize;
            let mut kept = 0usize;
            for (path, size) in &sized {
                // The file being written is off limits: truncating live
                // output would corrupt the block the writer is mid-way
                // through, and it is the one file the operator cannot
                // reconstruct.
                if *path == &self.current_file {
                    continue;
                }
                if total <= self.config.max_total_bytes {
                    kept += 1;
                    continue;
                }
                match fs::remove_file(path) {
                    Ok(()) => {
                        log::info!(
                            "Removing oldest data file to stay under the size budget \
                             ({} KiB, total {} MiB / {} MiB): {:?}",
                            size / 1024,
                            total / (1024 * 1024),
                            self.config.max_total_bytes / (1024 * 1024),
                            path
                        );
                        total -= size;
                        evicted += 1;
                    }
                    Err(e) => {
                        log::warn!("Failed to remove {:?} for size cleanup: {}", path, e);
                        // Not counted as freed, so the loop keeps trying the
                        // next-oldest instead of spinning on this one.
                    }
                }
            }

            // Nothing completed survived: the budget cannot even hold a
            // single rotation, so history is effectively disabled. Worth a
            // warning because the config looks like it retains data.
            if evicted > 0 && kept == 0 {
                log::warn!(
                    "max_total_mb ({} MiB) is smaller than one rotation's output; \
                     every completed data file is deleted as soon as it is closed. \
                     Raise max_total_mb or lower data_rotate_min.",
                    self.config.max_total_bytes / (1024 * 1024)
                );
            }
        }

        Ok(())
    }
}

impl Drop for RotatingStorage {
    fn drop(&mut self) {
        // SyscallFileWriter's Drop will flush and truncate automatically
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KB: u64 = 1024;

    fn cfg(dir: &Path, max_age_sec: u64, max_total_bytes: u64) -> StorageConfig {
        StorageConfig {
            output_dir: dir.to_path_buf(),
            prefix: "t".into(),
            extension: "dat".into(),
            rotate_interval_sec: 0,
            max_age_sec,
            max_total_bytes,
        }
    }

    /// Historical files, named so they sort *before* whatever
    /// `RotatingStorage::new` opens (which is stamped with the current year).
    fn seed(dir: &Path, n: usize, size: u64) -> Vec<PathBuf> {
        (0..n)
            .map(|i| {
                let p = dir.join(format!("t-20200101-{:06}.dat", i));
                fs::write(&p, vec![0u8; size as usize]).expect("seed file");
                p
            })
            .collect()
    }

    /// Data files still on disk, oldest first.
    fn remaining(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .expect("readdir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("t-") && n.ends_with(".dat"))
            .collect();
        v.sort();
        v
    }

    fn total_bytes(dir: &Path) -> u64 {
        remaining(dir)
            .iter()
            .map(|n| fs::metadata(dir.join(n)).map(|m| m.len()).unwrap_or(0))
            .sum()
    }

    #[test]
    fn size_budget_evicts_oldest_first_and_stops_at_the_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        // 100 KiB budget; the active file is empty, so 4x30 KiB of history is
        // 20 KiB over and exactly one eviction should bring it back under.
        let storage = RotatingStorage::new(cfg(dir.path(), 0, 100 * KB)).expect("storage");
        seed(dir.path(), 4, 30 * KB);

        storage.cleanup_old_files().expect("cleanup");

        let left = remaining(dir.path());
        // Oldest gone, the three newest plus the active file stay.
        assert!(
            !left.contains(&"t-20200101-000000.dat".to_string()),
            "oldest file should have been evicted, got {left:?}"
        );
        assert!(
            left.contains(&"t-20200101-000001.dat".to_string()),
            "eviction must stop as soon as the total fits, got {left:?}"
        );
        assert_eq!(total_bytes(dir.path()), 90 * KB);
    }

    #[test]
    fn size_budget_is_disabled_when_zero() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = RotatingStorage::new(cfg(dir.path(), 0, 0)).expect("storage");
        seed(dir.path(), 5, 1024 * KB);

        storage.cleanup_old_files().expect("cleanup");

        assert_eq!(
            total_bytes(dir.path()),
            5 * 1024 * KB,
            "nothing may be deleted"
        );
    }

    #[test]
    fn size_budget_never_evicts_the_file_being_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Budget far below what the active file alone holds.
        let mut storage = RotatingStorage::new(cfg(dir.path(), 0, 4 * KB)).expect("storage");
        let active = storage.current_path().to_path_buf();
        storage.write(&vec![7u8; 64 * KB as usize]).expect("write");
        storage.flush().expect("flush");
        seed(dir.path(), 3, 30 * KB);

        storage.cleanup_old_files().expect("cleanup");

        assert!(active.exists(), "the active file must survive any budget");
        assert_eq!(
            fs::metadata(&active).expect("stat").len(),
            64 * KB,
            "the active file must not be truncated either"
        );
        // Every completed file is expendable once the budget is this tight.
        assert_eq!(
            remaining(dir.path()),
            vec![active.file_name().unwrap().to_string_lossy().into_owned()],
            "only the active file should be left"
        );
    }

    #[test]
    fn size_budget_larger_than_the_directory_evicts_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = RotatingStorage::new(cfg(dir.path(), 0, 10 * 1024 * KB)).expect("storage");
        seed(dir.path(), 3, 30 * KB);

        storage.cleanup_old_files().expect("cleanup");

        assert_eq!(total_bytes(dir.path()), 90 * KB);
    }

    #[test]
    fn age_and_size_budgets_compose() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Age drops anything older than an hour; size then trims what is left
        // down to 60 KiB.
        let storage = RotatingStorage::new(cfg(dir.path(), 3600, 60 * KB)).expect("storage");
        let files = seed(dir.path(), 4, 30 * KB);

        // Backdate the two oldest past the age limit.
        let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for p in &files[..2] {
            fs::File::options()
                .write(true)
                .open(p)
                .expect("open")
                .set_modified(stale)
                .expect("set mtime");
        }

        storage.cleanup_old_files().expect("cleanup");

        let left = remaining(dir.path());
        assert!(
            !left.contains(&"t-20200101-000000.dat".to_string())
                && !left.contains(&"t-20200101-000001.dat".to_string()),
            "expired files must go first, got {left:?}"
        );
        // 60 KiB of history remains, which already fits the budget, so the
        // size pass must not evict anything further.
        assert_eq!(total_bytes(dir.path()), 60 * KB, "size pass over-evicted");
    }

    #[test]
    fn cleanup_ignores_files_that_are_not_ours() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage = RotatingStorage::new(cfg(dir.path(), 0, 1)).expect("storage");
        seed(dir.path(), 2, 30 * KB);
        // Neither the prefix nor the extension matches, so these are somebody
        // else's files and must be left alone even under a 1-byte budget.
        fs::write(
            dir.path().join("other-20200101-000000.dat"),
            vec![0u8; 4096],
        )
        .expect("foreign file");
        fs::write(dir.path().join("t-20200101-000000.log"), vec![0u8; 4096]).expect("foreign ext");

        storage.cleanup_old_files().expect("cleanup");

        assert!(dir.path().join("other-20200101-000000.dat").exists());
        assert!(dir.path().join("t-20200101-000000.log").exists());
    }

    #[test]
    fn rotation_applies_the_size_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        // End-to-end: the budget must be enforced by rotate(), not just by a
        // direct cleanup call.
        let mut storage = RotatingStorage::new(cfg(dir.path(), 0, 50 * KB)).expect("storage");
        seed(dir.path(), 4, 30 * KB);

        storage.rotate().expect("rotate");

        assert!(
            total_bytes(dir.path()) <= 50 * KB,
            "rotate() must enforce the budget, total is {} KiB",
            total_bytes(dir.path()) / KB
        );
    }
}
