//! `aurora backup`, `aurora restore` and the scheduled backup. The work is in
//! `aurora_store::snapshot`; this is the command line and the timer.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use aurora_store::snapshot::{self, Manifest};
use aurora_store::{StoreError, default_backup_dir, now_millis};
use tokio::task::JoinHandle;

use crate::config::{BackupConfig, RestoreConfig};

pub const DEFAULT_KEEP: usize = 14;

fn summary(manifest: &Manifest) -> String {
    let rows: i64 = manifest.tables.values().sum();
    format!(
        "schema version {}, {} tables, {rows} rows, {} files",
        manifest.schema_version,
        manifest.tables.len(),
        manifest.files.len()
    )
}

/// Takes one backup and prunes; returns the folder made and what it holds.
/// Blocking.
pub fn backup_now(
    db_path: &Path,
    root: &Path,
    keep: Option<usize>,
) -> Result<(PathBuf, Manifest), StoreError> {
    let made = snapshot::take(db_path, root)?;
    if let Some(keep) = keep {
        snapshot::prune(root, keep);
    }
    Ok(made)
}

pub fn run_backup(config: &BackupConfig) -> ExitCode {
    let root = config
        .to
        .clone()
        .unwrap_or_else(|| default_backup_dir(&config.db_path));
    match backup_now(&config.db_path, &root, config.keep) {
        Ok((folder, manifest)) => {
            println!(
                "Backup written to {} ({})",
                folder.display(),
                summary(&manifest)
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("aurora: {err}");
            ExitCode::FAILURE
        }
    }
}

pub fn run_restore(config: &RestoreConfig) -> ExitCode {
    match snapshot::restore(&config.backup, &config.db_path) {
        Ok(manifest) => {
            println!(
                "Restored {} to {} ({}). Start aurora with --db {} to use it.",
                config.backup.display(),
                config.db_path.display(),
                summary(&manifest),
                config.db_path.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("aurora: {err}");
            ExitCode::FAILURE
        }
    }
}

/// How long until the next scheduled backup is due, given the newest one.
fn first_delay(newest_created_at: Option<i64>, every: Duration, now: i64) -> Duration {
    let Some(created) = newest_created_at else {
        return Duration::ZERO;
    };
    let age = Duration::from_millis(u64::try_from(now.saturating_sub(created)).unwrap_or(0));
    every.saturating_sub(age)
}

/// Starts the schedule: a backup when one is due (none yet, or the newest is
/// older than `every`), then one every `every`. A failure is logged and the
/// next one is tried on schedule. Abort the handle to stop it.
pub fn spawn_schedule(
    db_path: PathBuf,
    root: PathBuf,
    every: Duration,
    keep: usize,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let newest = {
            let root = root.clone();
            tokio::task::spawn_blocking(move || snapshot::newest_created_at(&root))
                .await
                .ok()
                .flatten()
        };
        tokio::time::sleep(first_delay(newest, every, now_millis())).await;
        loop {
            let (db, dir) = (db_path.clone(), root.clone());
            match tokio::task::spawn_blocking(move || backup_now(&db, &dir, Some(keep))).await {
                Ok(Ok((folder, manifest))) => {
                    tracing::info!(folder = %folder.display(), "scheduled backup done: {}", summary(&manifest));
                }
                Ok(Err(err)) => tracing::error!(error = %err, "scheduled backup failed"),
                Err(_) => tracing::error!("scheduled backup panicked"),
            }
            tokio::time::sleep(every).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_backup_waits_only_for_what_is_missing() {
        let every = Duration::from_secs(3600);
        assert_eq!(first_delay(None, every, 1_000), Duration::ZERO);
        assert_eq!(first_delay(Some(0), every, 3_600_000), Duration::ZERO);
        assert_eq!(
            first_delay(Some(0), every, 600_000),
            Duration::from_secs(3000)
        );
        // A newest backup stamped in the future (clock moved back) waits one interval.
        assert_eq!(first_delay(Some(5_000), every, 0), every);
    }
}
