//! The one way Aurora writes a file outside the database.
//!
//! [`write_atomic`] writes a temporary file next to the target, flushes it to
//! disk, renames it over the target and flushes the folder, so a reader (or a
//! restart after a crash) sees the old file or the whole new one, never half.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::platform;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A name next to `path` that no other writer in any process uses at once.
fn temp_sibling(path: &Path) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}-{n}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// Replaces the file at `path` with `bytes`, all or nothing. On any error the
/// temporary file is removed and `path` is untouched.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_with(path, bytes, || {})
}

/// [`write_atomic`] that calls `before_rename` once the temporary file is
/// written and flushed, for a crash test to stop the process right there.
pub fn write_atomic_with(
    path: &Path,
    bytes: &[u8],
    before_rename: impl FnOnce(),
) -> std::io::Result<()> {
    let tmp = temp_sibling(path);
    let result = write_and_rename(&tmp, path, bytes, before_rename);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Like [`write_atomic`], creating the temporary file with private access.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = temp_sibling(path);
    let mut options = std::fs::OpenOptions::new();
    platform::private_file_mode(&mut options);
    let file = options.write(true).create_new(true).open(&tmp)?;
    let result = flush_and_rename(file, &tmp, path, bytes, || {});
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_and_rename(
    tmp: &Path,
    path: &Path,
    bytes: &[u8],
    before_rename: impl FnOnce(),
) -> std::io::Result<()> {
    flush_and_rename(std::fs::File::create(tmp)?, tmp, path, bytes, before_rename)
}

fn flush_and_rename(
    mut file: std::fs::File,
    tmp: &Path,
    path: &Path,
    bytes: &[u8],
    before_rename: impl FnOnce(),
) -> std::io::Result<()> {
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    before_rename();
    std::fs::rename(tmp, path)?;
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => platform::sync_dir(dir),
        _ => platform::sync_dir(Path::new(".")),
    }
}

/// Whether `err` means the disk (or the user's quota) is full.
pub fn is_disk_full(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::StorageFull {
        return true;
    }
    // Windows: ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL. Unix: ENOSPC, EDQUOT.
    matches!(err.raw_os_error(), Some(39 | 112 | 28 | 122))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_file_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 1, "only the target remains");
    }

    #[test]
    fn a_failed_write_keeps_the_old_file_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.json");
        write_atomic(&path, b"old").unwrap();
        // A folder in the way makes the rename fail after the temp file is written.
        let blocked = dir.path().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("inner"), "x").unwrap();
        assert!(write_atomic(&blocked, b"new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        let count = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(count, 2, "no temporary file is left behind");
    }

    #[test]
    fn recognises_disk_full() {
        assert!(is_disk_full(&std::io::Error::from(
            std::io::ErrorKind::StorageFull
        )));
        assert!(is_disk_full(&std::io::Error::from_raw_os_error(
            if cfg!(windows) { 112 } else { 28 }
        )));
        assert!(!is_disk_full(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
    }
}
