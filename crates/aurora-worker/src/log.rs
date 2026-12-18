//! The worker's log: `worker.log` in its folder (on Windows
//! `%LOCALAPPDATA%\Aurora\worker`), one line per event, also written to
//! standard error. When the file passes its size limit it is renamed to
//! `worker.log.1` (replacing the older one) and a new file is started, so the
//! log never takes more than about twice the limit.
//!
//! It never holds a secret: the worker key and the run keys are not logged.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const FILE_NAME: &str = "worker.log";
/// The size at which the file is rotated.
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;

struct Open {
    file: Option<File>,
    len: u64,
}

/// Cheap to clone; a failed write never stops the worker.
#[derive(Clone)]
pub struct Log {
    path: Option<PathBuf>,
    max: u64,
    echo: bool,
    open: Arc<Mutex<Open>>,
}

impl Log {
    /// A log in `path`, rotated at `max` bytes; `echo` also writes each line
    /// to standard error.
    pub fn to_file(path: &Path, max: u64, echo: bool) -> Result<Log, String> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .map_err(|err| format!("could not create {}: {err}", dir.display()))?;
        }
        let (file, len) =
            open(path).map_err(|err| format!("could not open {}: {err}", path.display()))?;
        Ok(Log {
            path: Some(path.to_path_buf()),
            max,
            echo,
            open: Arc::new(Mutex::new(Open {
                file: Some(file),
                len,
            })),
        })
    }

    /// Standard error only.
    pub fn stderr() -> Log {
        Log {
            path: None,
            max: MAX_BYTES,
            echo: true,
            open: Arc::new(Mutex::new(Open { file: None, len: 0 })),
        }
    }

    pub fn line(&self, text: &str) {
        let line = format!("{} {text}\n", timestamp(SystemTime::now()));
        if self.echo {
            eprint!("{line}");
        }
        let Some(path) = &self.path else {
            return;
        };
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if open.len.saturating_add(line.len() as u64) > self.max && open.len > 0 {
            open.file = None;
            let old = path.with_file_name(format!("{FILE_NAME}.1"));
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(path, &old);
            match self::open(path) {
                Ok((file, len)) => {
                    open.file = Some(file);
                    open.len = len;
                }
                Err(_) => return,
            }
        }
        if let Some(file) = open.file.as_mut()
            && file.write_all(line.as_bytes()).is_ok()
        {
            open.len = open.len.saturating_add(line.len() as u64);
        }
    }
}

fn open(path: &Path) -> std::io::Result<(File, u64)> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let len = file.metadata()?.len();
    Ok((file, len))
}

/// `2026-12-18T10:38:21Z`, in UTC.
fn timestamp(at: SystemTime) -> String {
    let secs = at
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let days = i64::try_from(secs / 86_400).unwrap_or_default();
    let rest = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Days since 1970-01-01 to a calendar date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dates_are_in_utc() {
        assert_eq!(timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let at = UNIX_EPOCH + Duration::from_secs(1_798_022_301);
        assert_eq!(timestamp(at), "2026-12-23T10:38:21Z");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400);
        assert_eq!(timestamp(leap), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn the_file_is_rotated_by_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let log = Log::to_file(&path, 200, false).unwrap();
        for n in 0..20 {
            log.line(&format!("line {n}"));
        }
        let now = std::fs::read_to_string(&path).unwrap();
        let old = std::fs::read_to_string(dir.path().join("worker.log.1")).unwrap();
        assert!(now.len() <= 200, "{now}");
        assert!(old.len() <= 200, "{old}");
        assert!(now.ends_with("line 19\n"), "{now}");
        let names = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(names, 2);
    }
}
