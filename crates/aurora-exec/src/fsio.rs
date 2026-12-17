//! Writing a file outside the database: a temporary name next to the target,
//! flushed, renamed over it and the folder flushed, so a reader (or a restart
//! after a crash) sees the old file or the whole new one, never half. The same
//! steps as the store's own writer, which this crate cannot depend on.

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
    write_atomic_with(path, bytes, |_| Ok(()))
}

/// [`write_atomic`] that calls `prepare` with the temporary file's path after
/// creating it empty and before writing `bytes`, for example to narrow who
/// may read it before a secret goes in. The rename keeps what it set.
pub fn write_atomic_with(
    path: &Path,
    bytes: &[u8],
    prepare: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let tmp = temp_sibling(path);
    let result = write_and_rename(&tmp, path, bytes, prepare);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_and_rename(
    tmp: &Path,
    path: &Path,
    bytes: &[u8],
    prepare: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut file = std::fs::File::create(tmp)?;
    prepare(tmp)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(tmp, path)?;
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => platform::sync_dir(dir),
        _ => platform::sync_dir(Path::new(".")),
    }
}
