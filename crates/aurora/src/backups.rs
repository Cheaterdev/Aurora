//! `aurora backup`, `aurora restore`, `aurora recover`, the scheduled backup and
//! the restore drill. The work is in `aurora_store::snapshot`; this is the
//! command line and the timers.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use aurora_store::snapshot::{self, DrillReport, Manifest};
use aurora_store::{Store, StoreError, default_backup_dir, now_millis};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use crate::config::{BackupConfig, RecoverConfig, RestoreConfig};
use crate::pages::time::utc_iso;

pub const DEFAULT_KEEP: usize = 14;
/// How often the restore drill runs when nothing else is configured.
pub const DEFAULT_DRILL_EVERY: Duration = Duration::from_secs(24 * 3600);
/// The first drill after start-up is not later than this, so a server that is
/// restarted often still drills.
const FIRST_DRILL_AFTER: Duration = Duration::from_secs(60);

fn summary(manifest: &Manifest) -> String {
    let rows: i64 = manifest.tables.values().sum();
    format!(
        "schema version {}, {} tables, {rows} rows, {} files",
        manifest.schema_version,
        manifest.tables.len(),
        manifest.files.len()
    )
}

/// Takes one backup (it is verified from the disk before it is accepted) and
/// prunes; returns the folder made and what it holds. Blocking.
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
                "Backup written to {} and verified ({})",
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
    match snapshot::restore_into(&config.backup, &config.db_path, config.force) {
        Ok(restored) => {
            println!(
                "Restored {} to {} ({}). Start aurora with --db {} to use it.",
                config.backup.display(),
                config.db_path.display(),
                summary(&restored.manifest),
                config.db_path.display()
            );
            if let Some(folder) = restored.moved_aside {
                println!(
                    "The files that were in the way were moved to {}; nothing was deleted.",
                    folder.display()
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("aurora: {err}");
            ExitCode::FAILURE
        }
    }
}

/// `2 h 5 min`, `3 d 4 h`, `45 s`.
fn age_text(millis: i64) -> String {
    let secs = millis.max(0) / 1000;
    let (days, hours, mins) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    if days > 0 {
        format!("{days} d {hours} h")
    } else if hours > 0 {
        format!("{hours} h {mins} min")
    } else if mins > 0 {
        format!("{mins} min {} s", secs % 60)
    } else {
        format!("{secs} s")
    }
}

pub fn run_recover(config: &RecoverConfig) -> ExitCode {
    let root = config
        .from
        .clone()
        .unwrap_or_else(|| default_backup_dir(&config.db_path));
    match snapshot::recover(&root, &config.db_path, config.force) {
        Ok(recovered) => {
            let manifest = &recovered.restored.manifest;
            println!(
                "Recovered {} from {} ({}).",
                config.db_path.display(),
                recovered.backup.display(),
                summary(manifest)
            );
            println!(
                "The restored state is from {}. Changes made after that time (up to {} ago) \
                 are not in it.",
                utc_iso(manifest.created_at),
                age_text(now_millis() - manifest.created_at)
            );
            if let Some(folder) = &recovered.restored.moved_aside {
                println!(
                    "The files that were in the way were moved to {}; nothing was deleted.",
                    folder.display()
                );
            }
            println!(
                "Start aurora with --db {} to use it.",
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

/// The error text for an event: the backup folder and the data folder are
/// replaced by placeholders, because events can be read through the API.
fn for_event(err: &StoreError, db_path: &Path, root: &Path) -> String {
    let mut text = err.to_string();
    let data = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    // The backup folder first: it usually lives inside the data folder.
    for (path, name) in [(Some(root.to_path_buf()), "<backups>"), (data, "<data>")] {
        if let Some(path) = path {
            text = text.replace(&path.display().to_string(), name);
        }
    }
    text
}

async fn record(store: &Store, kind: &'static str, payload: Value) {
    if let Err(err) = store
        .write(move |tx| snapshot::record_event(tx, kind, &payload))
        .await
    {
        tracing::warn!(error = %err, kind, "could not record the backup event");
    }
}

/// Starts the schedule: a backup when one is due (none yet, or the newest is
/// older than `every`), then one every `every`. A failure is logged as an error
/// and recorded as a `backup.failed` event, and the next one is tried on
/// schedule. Abort the handle to stop it.
pub fn spawn_schedule(
    store: Store,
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
                    tracing::info!(folder = %folder.display(), "scheduled backup done and verified: {}", summary(&manifest));
                }
                Ok(Err(err)) => {
                    tracing::error!(error = %err, "scheduled backup failed");
                    let reason = for_event(&err, &db_path, &root);
                    record(&store, "backup.failed", json!({ "reason": reason })).await;
                }
                Err(_) => {
                    tracing::error!("scheduled backup panicked");
                    record(
                        &store,
                        "backup.failed",
                        json!({ "reason": "the backup task panicked" }),
                    )
                    .await;
                }
            }
            tokio::time::sleep(every).await;
        }
    })
}

fn passed_payload(report: &DrillReport) -> Value {
    json!({
        "backup": report.backup.file_name().map(|n| n.to_string_lossy().into_owned()),
        "backup_created_at": report.created_at,
        "tables": report.tables,
        "rows": report.rows,
        "files": report.files,
    })
}

/// Starts the restore drill: the newest backup is restored into a scratch
/// folder inside the backup folder and compared with its manifest, soon after
/// start-up and then every `every`. The outcome is logged and recorded as a
/// `backup.drill_passed` or `backup.drill_failed` event; a failure is also
/// logged as an error. Abort the handle to stop it.
pub fn spawn_drill(
    store: Store,
    db_path: PathBuf,
    root: PathBuf,
    every: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(every.min(FIRST_DRILL_AFTER)).await;
        loop {
            let dir = root.clone();
            match tokio::task::spawn_blocking(move || snapshot::drill(&dir)).await {
                Ok(Ok(Some(report))) => {
                    tracing::info!(
                        backup = %report.backup.display(),
                        tables = report.tables,
                        rows = report.rows,
                        files = report.files,
                        "restore drill passed"
                    );
                    record(&store, "backup.drill_passed", passed_payload(&report)).await;
                }
                Ok(Ok(None)) => tracing::info!("restore drill skipped: there is no backup yet"),
                Ok(Err(err)) => {
                    tracing::error!(error = %err, "RESTORE DRILL FAILED: the newest backup does not restore");
                    let reason = for_event(&err, &db_path, &root);
                    record(&store, "backup.drill_failed", json!({ "reason": reason })).await;
                }
                Err(_) => {
                    tracing::error!("RESTORE DRILL FAILED: the drill panicked");
                    record(
                        &store,
                        "backup.drill_failed",
                        json!({ "reason": "the drill panicked" }),
                    )
                    .await;
                }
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

    #[test]
    fn ages_read_naturally() {
        assert_eq!(age_text(-5), "0 s");
        assert_eq!(age_text(45_000), "45 s");
        assert_eq!(age_text(125_000), "2 min 5 s");
        assert_eq!(age_text(7_500_000), "2 h 5 min");
        assert_eq!(age_text(100_000_000), "1 d 3 h");
    }

    #[test]
    fn event_text_hides_the_folders() {
        let err = StoreError::Snapshot("cannot write D:/data/aurora.db.backups/x: denied".into());
        let text = for_event(
            &err,
            Path::new("D:/data/aurora.db"),
            Path::new("D:/data/aurora.db.backups"),
        );
        assert!(!text.contains("D:/data"), "{text}");
        assert!(text.contains("<backups>/x"), "{text}");
    }
}
