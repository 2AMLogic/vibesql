// ============================================================================
// Durable file publication helpers (#6774)
// ============================================================================
//
// Checkpoints and replacement WALs are published with the classic
// crash-safe sequence:
//
//   write temp file → flush → fsync temp file → rename over final path
//                   → fsync parent directory
//
// Without the temp-file fsync, a power loss after the rename can leave the
// final pathname pointing at a zero-length or partially written file; without
// the directory fsync, the rename itself (or a newly created file's directory
// entry) may not survive. `rename` alone only gives atomicity with respect to
// other processes, not durability.
//
// Directory fsync is supported on Unix. On other native platforms (Windows)
// directory handles cannot be fsynced through `std`, so the directory step is
// a no-op there; file contents are still synced.
//
// Every syscall in the sequence goes through a `fail_point` seam so tests can
// inject a failure at each step and verify ordering/propagation. The seam is a
// no-op outside `cfg(test)`.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use crate::StorageError;

/// The parent directory of `path`, mapping a bare file name to `.`.
pub(crate) fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// fsync a directory so entries created/renamed inside it are durable.
pub(crate) fn sync_dir(dir: &Path) -> Result<(), StorageError> {
    record_sync(dir);
    fail_point(FailPoint::DirSync, dir).and_then(|()| sync_dir_impl(dir)).map_err(|e| {
        StorageError::IoError(format!("Failed to sync directory {}: {}", dir.display(), e))
    })
}

#[cfg(unix)]
fn sync_dir_impl(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir_impl(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// fsync a fully written temp file before it is published.
pub(crate) fn sync_temp_file(file: &File, path: &Path) -> Result<(), StorageError> {
    record_sync(path);
    fail_point(FailPoint::TempSync, path).and_then(|()| file.sync_all()).map_err(|e| {
        StorageError::IoError(format!("Failed to sync temp file {}: {}", path.display(), e))
    })
}

/// Error from [`publish_renamed`], recording whether the rename happened.
#[derive(Debug)]
pub(crate) struct PublishError {
    /// The underlying failure.
    pub error: StorageError,
    /// `true` when the rename succeeded (so `final_path` now names the new
    /// file) and only the subsequent directory sync failed. Callers must not
    /// assume the old file is still reachable through `final_path` in that
    /// case.
    pub replaced: bool,
}

/// Rename an already-synced temp file over `final_path`, then fsync the
/// parent directory so the rename is durable.
pub(crate) fn publish_renamed(temp_path: &Path, final_path: &Path) -> Result<(), PublishError> {
    fail_point(FailPoint::Rename, final_path)
        .and_then(|()| fs::rename(temp_path, final_path))
        .map_err(|e| {
            // Best effort: do not leave the temp file behind.
            let _ = fs::remove_file(temp_path);
            PublishError {
                error: StorageError::IoError(format!(
                    "Failed to rename {} over {}: {}",
                    temp_path.display(),
                    final_path.display(),
                    e
                )),
                replaced: false,
            }
        })?;

    sync_dir(&parent_dir(final_path)).map_err(|error| PublishError {
        error: StorageError::IoError(format!(
            "{} was replaced but the rename may not be durable: {}",
            final_path.display(),
            error
        )),
        replaced: true,
    })
}

/// `create_dir_all`, then make the directory entries durable.
///
/// The parent of `dir` is always fsynced — not only when `dir` was created by
/// this call — because a directory created by an earlier call that crashed
/// before its parent fsync already "exists" but may not survive a power loss.
/// The parent of every ancestor newly created by this call is fsynced too.
pub(crate) fn create_dir_all_durable(dir: &Path) -> Result<(), StorageError> {
    // Ancestors (above `dir`) that are missing and will be created here.
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cur = dir.parent();
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p.exists() {
            break;
        }
        missing.push(p.to_path_buf());
        cur = p.parent();
    }

    fs::create_dir_all(dir)
        .map_err(|e| StorageError::IoError(format!("Failed to create dir: {}", e)))?;

    // Sync parents from the outermost newly-created ancestor inward, then the
    // leaf's own parent.
    for created in missing.iter().rev() {
        sync_dir(&parent_dir(created))?;
    }
    sync_dir(&parent_dir(dir))
}

// ============================================================================
// Fault injection seam (test-only)
// ============================================================================

/// Points in the publication sequence where tests can inject a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum FailPoint {
    /// fsync of a fully written temp file (keyed by the temp file path).
    TempSync,
    /// rename of the temp file over the final path (keyed by the final path).
    Rename,
    /// fsync of a directory (keyed by the directory path).
    DirSync,
    /// Reopening the live WAL writer after replacement (keyed by WAL path).
    Reopen,
    /// Cutting a torn WAL tail and fsyncing the WAL (keyed by WAL path).
    TailTruncate,
}

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn fail_point(_point: FailPoint, _path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(not(test))]
#[inline(always)]
fn record_sync(_path: &Path) {}

#[cfg(test)]
pub(crate) use test_failpoints::{arm_fail_point, fail_point, record_sync, syncs_under};

#[cfg(test)]
mod test_failpoints {
    use std::sync::Mutex;

    use super::*;

    /// Armed failpoints, keyed by (point, path). Keyed by path so tests
    /// running in parallel (each in its own temp dir) never interfere.
    static ARMED: Mutex<Vec<(FailPoint, PathBuf)>> = Mutex::new(Vec::new());

    /// Every fsync issued through this module (temp files and directories).
    static SYNCS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn record_sync(path: &Path) {
        SYNCS.lock().unwrap().push(path.to_path_buf());
    }

    /// Number of fsyncs this module has issued on paths under `root`
    /// (scoped by path so parallel tests in separate temp dirs don't mix).
    pub(crate) fn syncs_under(root: &Path) -> usize {
        SYNCS.lock().unwrap().iter().filter(|p| p.starts_with(root)).count()
    }

    /// Arm a one-shot failure for `point` at `path`.
    pub(crate) fn arm_fail_point(point: FailPoint, path: &Path) {
        ARMED.lock().unwrap().push((point, path.to_path_buf()));
    }

    pub(crate) fn fail_point(point: FailPoint, path: &Path) -> io::Result<()> {
        let mut armed = ARMED.lock().unwrap();
        if let Some(i) = armed.iter().position(|(p, armed_path)| *p == point && armed_path == path)
        {
            armed.remove(i);
            return Err(io::Error::other(format!("injected {:?} failure", point)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn test_sync_dir_succeeds_on_real_directory() {
        let dir = TempDir::new().unwrap();
        sync_dir(dir.path()).expect("directory fsync must succeed on a native temp dir");
    }

    #[test]
    fn test_publish_renamed_replaces_and_syncs() {
        let dir = TempDir::new().unwrap();
        let final_path = dir.path().join("x.dat");
        let temp_path = dir.path().join("x.tmp");
        fs::write(&final_path, b"old").unwrap();
        {
            let mut f = File::create(&temp_path).unwrap();
            f.write_all(b"new").unwrap();
            sync_temp_file(&f, &temp_path).unwrap();
        }
        publish_renamed(&temp_path, &final_path).unwrap();
        assert_eq!(fs::read(&final_path).unwrap(), b"new");
        assert!(!temp_path.exists());
    }

    #[test]
    fn test_publish_rename_failure_keeps_old_file() {
        let dir = TempDir::new().unwrap();
        let final_path = dir.path().join("x.dat");
        let temp_path = dir.path().join("x.tmp");
        fs::write(&final_path, b"old").unwrap();
        fs::write(&temp_path, b"new").unwrap();
        arm_fail_point(FailPoint::Rename, &final_path);
        let err = publish_renamed(&temp_path, &final_path).unwrap_err();
        assert!(!err.replaced);
        assert_eq!(fs::read(&final_path).unwrap(), b"old");
        assert!(!temp_path.exists(), "temp file is cleaned up on rename failure");
    }

    #[test]
    fn test_publish_dir_sync_failure_reports_replaced() {
        let dir = TempDir::new().unwrap();
        let final_path = dir.path().join("x.dat");
        let temp_path = dir.path().join("x.tmp");
        fs::write(&final_path, b"old").unwrap();
        fs::write(&temp_path, b"new").unwrap();
        arm_fail_point(FailPoint::DirSync, dir.path());
        let err = publish_renamed(&temp_path, &final_path).unwrap_err();
        assert!(err.replaced, "a post-rename failure must report that the path was replaced");
        assert_eq!(fs::read(&final_path).unwrap(), b"new");
    }

    #[test]
    fn test_create_dir_all_durable_creates_nested() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("a").join("b");
        create_dir_all_durable(&nested).unwrap();
        assert!(nested.is_dir());
        // Idempotent on an existing directory.
        create_dir_all_durable(&nested).unwrap();
    }

    /// A directory that already exists (e.g. created by an earlier call that
    /// crashed before syncing its parent) still gets its parent fsynced.
    #[test]
    fn test_create_dir_all_durable_syncs_parent_of_existing_dir() {
        let dir = TempDir::new().unwrap();
        let existing = dir.path().join("pre-existing");
        fs::create_dir(&existing).unwrap();
        arm_fail_point(FailPoint::DirSync, dir.path());
        assert!(
            create_dir_all_durable(&existing).is_err(),
            "the parent of an existing directory must still be fsynced"
        );
    }

    #[test]
    fn test_create_dir_all_durable_propagates_parent_sync_failure() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("c");
        arm_fail_point(FailPoint::DirSync, dir.path());
        assert!(create_dir_all_durable(&nested).is_err());
    }
}
