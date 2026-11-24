//! Full backups: the database plus the files that live beside it (run
//! transcripts), in one folder, and the restore that brings them back.
//!
//! A backup is a folder `aurora-backup-<UTC stamp>` holding `aurora.db` (a
//! consistent copy made with SQLite's online backup, so the server may keep
//! running), `files/...` and `manifest.json` (schema version, a row count per
//! table, and a SHA-256 of every file). The folder is built under a `.tmp`
//! name, flushed, and renamed, so only complete backups carry the final name.
//!
//! Working copies (`worktrees/`) are not part of a backup: they are git
//! checkouts that a run recreates, and their branches live in the repository.
//!
//! # Verified backups
//!
//! Right after a backup is written, and before it gets its final name, it is
//! verified from the disk: every hash in the manifest is re-read, the database
//! copy is opened and integrity-checked, and its schema version and row counts
//! are compared. The outcome goes into `verified.json` in the backup folder
//! (written atomically). A backup that fails its own verification keeps its
//! final name, marked `verified: false`, so the failure stays visible; retention
//! never deletes the newest verified backup, and [`recover`] only restores a
//! backup that passes verification again at that moment.
//!
//! [`drill`] proves the whole path: it restores the newest backup into a
//! scratch folder inside the backup folder and compares the result with the
//! manifest.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::failpoints::{self, Point};
use crate::{IntegrityCheck, StoreError, backup::utc_stamp, fsio, integrity, now_millis, platform};

pub const PREFIX: &str = "aurora-backup-";
pub const MANIFEST: &str = "manifest.json";
/// The outcome of verifying a backup right after it was written.
pub const VERIFIED: &str = "verified.json";
/// Scratch folders of the restore drill start with this.
const DRILL_PREFIX: &str = "aurora-drill-";
/// Where a restore stages the data folders before putting them in place.
const STAGING: &str = ".aurora-restore-staging";
const DB_FILE: &str = "aurora.db";
const FILES_DIR: &str = "files";
/// Folders of the data folder that a backup carries.
const DATA_FOLDERS: &[&str] = &["transcripts"];
const FORMAT: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Relative to the data folder, forward slashes.
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub created_at: i64,
    pub schema_version: i64,
    pub database: FileEntry,
    /// Row count of every table in the copied database.
    pub tables: BTreeMap<String, i64>,
    pub files: Vec<FileEntry>,
}

fn err(what: impl std::fmt::Display) -> StoreError {
    StoreError::Snapshot(what.to_string())
}

fn io(context: &str, path: &Path, e: std::io::Error) -> StoreError {
    err(format!("{context} {}: {e}", path.display()))
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

pub(crate) fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((to_hex(&hasher.finalize()), total))
}

fn sync_file(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.sync_all())
}

fn table_counts(conn: &Connection) -> Result<BTreeMap<String, i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut counts = BTreeMap::new();
    for name in names {
        let n: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM \"{}\"", name.replace('"', "\"\"")),
            [],
            |r| r.get(0),
        )?;
        counts.insert(name, n);
    }
    Ok(counts)
}

fn schema_version(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |r| r.get(0),
    )?)
}

/// Opens a copy read-only, runs the quick check and returns its version and counts.
fn inspect(db: &Path) -> Result<(i64, BTreeMap<String, i64>), StoreError> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| {
        err(format!(
            "cannot open the database copy {}: {e}",
            db.display()
        ))
    })?;
    integrity::run(&conn, IntegrityCheck::Quick).map_err(|d| {
        err(format!(
            "the database copy {} is damaged: {d}",
            db.display()
        ))
    })?;
    Ok((schema_version(&conn)?, table_counts(&conn)?))
}

/// Takes a full backup of the database at `db_path` (and its data folder)
/// into a new folder under `dest_root`. Safe beside a running server: the
/// database is read through its own connection and never locked for writing.
/// Blocking.
pub fn take(db_path: &Path, dest_root: &Path) -> Result<(PathBuf, Manifest), StoreError> {
    if !db_path.is_file() {
        return Err(err(format!("{} is not a database file", db_path.display())));
    }
    let data_dir = data_dir_of(db_path);
    std::fs::create_dir_all(dest_root).map_err(|e| io("cannot create", dest_root, e))?;
    remove_leftovers(dest_root);

    let base = format!("{PREFIX}{}", utc_stamp(SystemTime::now()));
    let mut final_dir = dest_root.join(&base);
    let mut n = 1;
    while final_dir.exists() {
        final_dir = dest_root.join(format!("{base}-{n}"));
        n += 1;
    }
    let mut tmp_name = final_dir.as_os_str().to_os_string();
    tmp_name.push(".tmp");
    let tmp_dir = PathBuf::from(tmp_name);

    let result = build(db_path, &data_dir, &tmp_dir).and_then(|manifest| {
        // Read back what is on the disk now, not what was just written.
        let verdict = verify(&tmp_dir).map(|_| ());
        let note = verdict.as_ref().err().map(ToString::to_string);
        write_marker(&tmp_dir, note.as_deref())?;
        std::fs::rename(&tmp_dir, &final_dir)
            .map_err(|e| io("cannot move into place", &final_dir, e))?;
        platform::sync_dir(dest_root).map_err(|e| io("cannot flush", dest_root, e))?;
        // A backup that failed its check stays, marked, so the failure is visible.
        verdict.map(|()| manifest).map_err(|e| {
            err(format!(
                "the backup {} failed verification: {e}",
                final_dir.display()
            ))
        })
    });
    match result {
        Ok(manifest) => Ok((final_dir, manifest)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp_dir);
            Err(e)
        }
    }
}

fn build(db_path: &Path, data_dir: &Path, tmp_dir: &Path) -> Result<Manifest, StoreError> {
    std::fs::create_dir(tmp_dir).map_err(|e| io("cannot create", tmp_dir, e))?;
    let db_copy = tmp_dir.join(DB_FILE);
    {
        let source = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        source.busy_timeout(Duration::from_secs(5))?;
        let mut dest = Connection::open(&db_copy)?;
        Backup::new(&source, &mut dest)
            .and_then(|b| b.run_to_completion(256, Duration::ZERO, None))
            .map_err(|e| err(format!("copying the database failed: {e}")))?;
        // A single self-contained file, not a WAL pair.
        dest.pragma_update(None, "journal_mode", "DELETE")?;
        dest.close().map_err(|(_, e)| e)?;
    }
    sync_file(&db_copy).map_err(|e| io("cannot flush", &db_copy, e))?;
    let (schema_version, tables) = inspect(&db_copy)?;
    let (sha256, bytes) = hash_file(&db_copy).map_err(|e| io("cannot read", &db_copy, e))?;

    let mut files = Vec::new();
    for folder in DATA_FOLDERS {
        let from = data_dir.join(folder);
        if from.is_dir() {
            copy_tree(
                &from,
                folder,
                &tmp_dir.join(FILES_DIR).join(folder),
                &mut files,
            )?;
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    failpoints::hit(Point::BackupMidCopy);

    let manifest = Manifest {
        format: FORMAT,
        created_at: now_millis(),
        schema_version,
        database: FileEntry {
            path: DB_FILE.to_owned(),
            sha256,
            bytes,
        },
        tables,
        files,
    };
    let text = serde_json::to_vec_pretty(&manifest)?;
    fsio::write_atomic(&tmp_dir.join(MANIFEST), &text)
        .map_err(|e| io("cannot write", &tmp_dir.join(MANIFEST), e))?;
    platform::sync_dir(tmp_dir).map_err(|e| io("cannot flush", tmp_dir, e))?;
    Ok(manifest)
}

/// Copies a folder of plain files, recording each copy (not the source, which
/// may still be growing) in `out`.
fn copy_tree(
    from: &Path,
    rel: &str,
    to: &Path,
    out: &mut Vec<FileEntry>,
) -> Result<(), StoreError> {
    std::fs::create_dir_all(to).map_err(|e| io("cannot create", to, e))?;
    let entries = std::fs::read_dir(from).map_err(|e| io("cannot read", from, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io("cannot read", from, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type().map_err(|e| io("cannot read", from, e))?;
        let rel_path = format!("{rel}/{name}");
        let target = to.join(&name);
        if kind.is_dir() {
            copy_tree(&entry.path(), &rel_path, &target, out)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)
                .map_err(|e| io("cannot copy", &entry.path(), e))?;
            sync_file(&target).map_err(|e| io("cannot flush", &target, e))?;
            let (sha256, bytes) = hash_file(&target).map_err(|e| io("cannot read", &target, e))?;
            out.push(FileEntry {
                path: rel_path,
                sha256,
                bytes,
            });
        }
    }
    Ok(())
}

fn data_dir_of(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn remove_leftovers(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(PREFIX) && name.ends_with(".tmp") && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Reads the manifest and checks every file, the database's integrity, its
/// schema version and its row counts against it.
pub fn verify(backup: &Path) -> Result<Manifest, StoreError> {
    let manifest_path = backup.join(MANIFEST);
    let text = std::fs::read(&manifest_path).map_err(|e| io("cannot read", &manifest_path, e))?;
    let manifest: Manifest = serde_json::from_slice(&text).map_err(|e| {
        err(format!(
            "{} is not a backup manifest: {e}",
            manifest_path.display()
        ))
    })?;
    if manifest.format != FORMAT {
        return Err(err(format!(
            "the backup has format {}, this build reads format {FORMAT}",
            manifest.format
        )));
    }
    if manifest.database.path != DB_FILE {
        return Err(err("the manifest names an unexpected database file"));
    }
    let db = backup.join(DB_FILE);
    check_entry(&db, &manifest.database)?;
    for file in &manifest.files {
        check_entry(
            &backup.join(FILES_DIR).join(safe_relative(&file.path)?),
            file,
        )?;
    }
    let (version, tables) = inspect(&db)?;
    if version != manifest.schema_version || tables != manifest.tables {
        return Err(err(
            "the database in the backup does not match its manifest (schema version or row counts differ)",
        ));
    }
    Ok(manifest)
}

fn check_entry(path: &Path, entry: &FileEntry) -> Result<(), StoreError> {
    let (sha256, bytes) = hash_file(path).map_err(|e| io("cannot read", path, e))?;
    if sha256 != entry.sha256 || bytes != entry.bytes {
        return Err(err(format!(
            "{} does not match the manifest; the backup is damaged",
            path.display()
        )));
    }
    Ok(())
}

/// A manifest path must stay inside the data folder.
fn safe_relative(path: &str) -> Result<PathBuf, StoreError> {
    let p = Path::new(path);
    let ok = !path.is_empty()
        && p.components().all(|c| matches!(c, Component::Normal(_)))
        && p.components().next().is_some_and(|c| {
            DATA_FOLDERS
                .iter()
                .any(|f| matches!(c, Component::Normal(n) if n == *f))
        });
    if ok {
        Ok(p.to_path_buf())
    } else {
        Err(err(format!("the manifest names an unsafe path {path:?}")))
    }
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub manifest: Manifest,
    /// Where the files that were in the way went, when the restore moved any aside.
    pub moved_aside: Option<PathBuf>,
}

/// Restores `backup` as the database `db_path` (and its files beside it).
/// The target must not exist: this builds a fresh data folder and never
/// overwrites one. Blocking.
pub fn restore(backup: &Path, db_path: &Path) -> Result<Manifest, StoreError> {
    restore_into(backup, db_path, false).map(|r| r.manifest)
}

/// Like [`restore`]; with `move_aside` an existing database (and its `-wal`,
/// `-shm`, `.running` and the transcripts folder) is first moved, not deleted,
/// into `replaced-<UTC stamp>` beside the database. The backup is verified
/// before anything is moved, and if the restore fails the moved files go back.
/// Stop the server first: a running server holds the files.
pub fn restore_into(
    backup: &Path,
    db_path: &Path,
    move_aside: bool,
) -> Result<Restored, StoreError> {
    let manifest = verify(backup)?;
    let data_dir = data_dir_of(db_path);
    let moved = if move_aside {
        move_existing_aside(db_path, &data_dir)?
    } else {
        None
    };
    match place(backup, &manifest, db_path) {
        Ok(()) => Ok(Restored {
            manifest,
            moved_aside: moved.map(|m| m.folder),
        }),
        Err(e) => match moved {
            None => Err(e),
            Some(m) => Err(match m.put_back() {
                Ok(()) => err(format!(
                    "{e} (the files that were in the way are back where they were)"
                )),
                Err(back) => err(format!(
                    "{e}; and putting the files back failed ({back}); they are in {}",
                    m.folder.display()
                )),
            }),
        },
    }
}

/// Everything a restore would refuse over, in the order it is moved.
fn existing_targets(db_path: &Path, data_dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for suffix in ["", "-wal", "-shm", ".running"] {
        let mut name = db_path.as_os_str().to_os_string();
        name.push(suffix);
        let path = PathBuf::from(name);
        if path.exists() {
            found.push(path);
        }
    }
    for folder in DATA_FOLDERS {
        let path = data_dir.join(folder);
        if path.exists() {
            found.push(path);
        }
    }
    found
}

struct Moved {
    folder: PathBuf,
    /// (original, where it is now)
    pairs: Vec<(PathBuf, PathBuf)>,
}

impl Moved {
    fn put_back(&self) -> std::io::Result<()> {
        for (from, now) in self.pairs.iter().rev() {
            std::fs::rename(now, from)?;
        }
        let _ = std::fs::remove_dir(&self.folder);
        Ok(())
    }
}

fn move_existing_aside(db_path: &Path, data_dir: &Path) -> Result<Option<Moved>, StoreError> {
    let targets = existing_targets(db_path, data_dir);
    if targets.is_empty() {
        return Ok(None);
    }
    let base = format!("replaced-{}", utc_stamp(SystemTime::now()));
    let mut folder = data_dir.join(&base);
    let mut n = 1;
    while folder.exists() {
        folder = data_dir.join(format!("{base}-{n}"));
        n += 1;
    }
    std::fs::create_dir_all(&folder).map_err(|e| io("cannot create", &folder, e))?;
    let mut moved = Moved {
        folder: folder.clone(),
        pairs: Vec::new(),
    };
    for from in targets {
        let name = from.file_name().unwrap_or_default();
        let now = folder.join(name);
        if let Err(e) = std::fs::rename(&from, &now) {
            let put_back = moved.put_back();
            let context = format!("cannot move {} aside: {e}", from.display());
            return Err(match put_back {
                Ok(()) => err(context),
                Err(back) => err(format!(
                    "{context}; and putting the files back failed ({back}); they are in {}",
                    folder.display()
                )),
            });
        }
        moved.pairs.push((from, now));
    }
    Ok(Some(moved))
}

/// Files go first, staged beside the data folder's contents and renamed into
/// place, and the database last, so a database file only exists once everything
/// else is there. A failure removes what this call put in place.
fn place(backup: &Path, manifest: &Manifest, db_path: &Path) -> Result<(), StoreError> {
    let data_dir = data_dir_of(db_path);
    for suffix in ["", "-wal", "-shm", ".running"] {
        let mut name = db_path.as_os_str().to_os_string();
        name.push(suffix);
        if Path::new(&name).exists() {
            return Err(err(format!(
                "{} already exists; restore only into a clean location (move or remove it first)",
                Path::new(&name).display()
            )));
        }
    }
    for folder in DATA_FOLDERS {
        let existing = data_dir.join(folder);
        if existing.exists() {
            return Err(err(format!(
                "{} already exists; restore only into a clean location",
                existing.display()
            )));
        }
    }
    std::fs::create_dir_all(&data_dir).map_err(|e| io("cannot create", &data_dir, e))?;

    let staging = data_dir.join(STAGING);
    let mut placed = Vec::new();
    let result = stage_and_place(backup, manifest, db_path, &data_dir, &staging, &mut placed);
    let _ = std::fs::remove_dir_all(&staging);
    if result.is_err() {
        // Only what this call created: the checks above proved none of it existed.
        for path in &placed {
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            };
        }
        let _ = std::fs::remove_file(restore_tmp(db_path));
    }
    result
}

fn restore_tmp(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(".restore.tmp");
    PathBuf::from(name)
}

fn stage_and_place(
    backup: &Path,
    manifest: &Manifest,
    db_path: &Path,
    data_dir: &Path,
    staging: &Path,
    placed: &mut Vec<PathBuf>,
) -> Result<(), StoreError> {
    // A kill leaves these behind; they are ours and never hold live data.
    let _ = std::fs::remove_dir_all(staging);
    let _ = std::fs::remove_file(restore_tmp(db_path));
    std::fs::create_dir(staging).map_err(|e| io("cannot create", staging, e))?;

    for file in &manifest.files {
        let rel = safe_relative(&file.path)?;
        let source = backup.join(FILES_DIR).join(&rel);
        let target = staging.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io("cannot create", parent, e))?;
        }
        copy_into_place(&source, &target)?;
    }
    failpoints::hit(Point::RestoreStaged);
    for folder in DATA_FOLDERS {
        let from = staging.join(folder);
        if from.is_dir() {
            platform::sync_dir(&from).map_err(|e| io("cannot flush", &from, e))?;
            let to = data_dir.join(folder);
            std::fs::rename(&from, &to).map_err(|e| io("cannot move into place", &to, e))?;
            placed.push(to);
        }
    }
    platform::sync_dir(data_dir).map_err(|e| io("cannot flush", data_dir, e))?;
    placed.push(db_path.to_path_buf());
    copy_into_place(&backup.join(DB_FILE), db_path)?;
    platform::sync_dir(data_dir).map_err(|e| io("cannot flush", data_dir, e))?;

    let (version, tables) = inspect(db_path)?;
    if version != manifest.schema_version || tables != manifest.tables {
        return Err(err("the restored database does not match the backup"));
    }
    Ok(())
}

fn copy_into_place(source: &Path, target: &Path) -> Result<(), StoreError> {
    let mut tmp_name = target.as_os_str().to_os_string();
    tmp_name.push(".restore.tmp");
    let tmp = PathBuf::from(tmp_name);
    let result = std::fs::copy(source, &tmp)
        .and_then(|_| sync_file(&tmp))
        .and_then(|()| std::fs::rename(&tmp, target));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(io("cannot restore", target, e));
    }
    Ok(())
}

/// Completed backup folders under `root`, oldest first.
pub fn list(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(PREFIX) && !name.ends_with(".tmp") && e.path().join(MANIFEST).is_file()
        })
        .map(|e| e.path())
        .collect();
    found.sort_by_key(|p| {
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        // `<stamp>` before `<stamp>-1`: a longer name with the same stamp is later.
        (
            name.get(..PREFIX.len() + 16).unwrap_or(&name).to_owned(),
            name.len(),
            name,
        )
    });
    found
}

/// Deletes all but the newest `keep` completed backups under `root`, except
/// that the newest verified backup is never deleted, however old it is (the
/// newer ones may all have failed verification). Returns how many were
/// removed. Only folders this module made are touched.
pub fn prune(root: &Path, keep: usize) -> usize {
    let all = list(root);
    let surplus = all.len().saturating_sub(keep.max(1));
    let protected = all
        .iter()
        .rposition(|p| verification(p).is_some_and(|v| v.verified));
    all.into_iter()
        .enumerate()
        .take(surplus)
        .filter(|(i, _)| Some(*i) != protected)
        .filter(|(_, p)| std::fs::remove_dir_all(p).is_ok())
        .count()
}

/// The recorded outcome of verifying a backup right after it was written (or
/// of the last [`verify_and_mark`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub verified: bool,
    /// Unix milliseconds.
    pub at: i64,
    /// Why it failed, when it did.
    pub error: Option<String>,
}

/// The marker of `backup`; `None` when it has none or it cannot be read.
pub fn verification(backup: &Path) -> Option<Verification> {
    let text = std::fs::read(backup.join(VERIFIED)).ok()?;
    serde_json::from_slice(&text).ok()
}

fn write_marker(backup: &Path, error: Option<&str>) -> Result<(), StoreError> {
    let marker = Verification {
        verified: error.is_none(),
        at: now_millis(),
        error: error.map(str::to_owned),
    };
    let path = backup.join(VERIFIED);
    fsio::write_atomic(&path, &serde_json::to_vec_pretty(&marker)?)
        .map_err(|e| io("cannot write", &path, e))
}

/// Verifies `backup` again and records the outcome in its marker.
pub fn verify_and_mark(backup: &Path) -> Result<Manifest, StoreError> {
    let result = verify(backup);
    write_marker(
        backup,
        result.as_ref().err().map(ToString::to_string).as_deref(),
    )?;
    result
}

/// The newest completed backup whose marker says it verified.
pub fn newest_verified(root: &Path) -> Option<PathBuf> {
    list(root)
        .into_iter()
        .rev()
        .find(|p| verification(p).is_some_and(|v| v.verified))
}

/// The backup to restore from `root`: the newest one that carries a passing
/// marker and verifies again now; when none does, the newest unmarked one that
/// verifies. A backup marked as failed is never chosen.
pub fn restorable(root: &Path) -> Result<(PathBuf, Manifest), StoreError> {
    let all = list(root);
    if all.is_empty() {
        return Err(err(format!("there is no backup under {}", root.display())));
    }
    let mut marked = Vec::new();
    let mut unmarked = Vec::new();
    for path in all.into_iter().rev() {
        match verification(&path) {
            Some(v) if v.verified => marked.push(path),
            Some(_) => {}
            None => unmarked.push(path),
        }
    }
    let mut last = None;
    for path in marked.into_iter().chain(unmarked) {
        match verify(&path) {
            Ok(manifest) => return Ok((path, manifest)),
            Err(e) => last = Some(e.to_string()),
        }
    }
    Err(err(format!(
        "no backup under {} can be restored{}",
        root.display(),
        last.map(|e| format!(" (the last one tried: {e})"))
            .unwrap_or_default()
    )))
}

/// What a passed restore drill compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrillReport {
    pub backup: PathBuf,
    /// When the drilled backup was taken (ms since epoch).
    pub created_at: i64,
    pub tables: usize,
    pub rows: i64,
    pub files: usize,
}

/// Restores the newest backup under `root` into a scratch folder inside `root`
/// (never the data folder), compares the database's schema version, every
/// table's row count and the hash of every file with the manifest, and removes
/// the scratch folder. `Ok(None)`: there is no backup yet. Blocking.
pub fn drill(root: &Path) -> Result<Option<DrillReport>, StoreError> {
    sweep_scratch(root);
    let Some(backup) = list(root).pop() else {
        return Ok(None);
    };
    let scratch = root.join(format!(
        "{DRILL_PREFIX}{}-{}",
        utc_stamp(SystemTime::now()),
        std::process::id()
    ));
    let result = drill_in(&backup, &scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    result.map(Some)
}

fn sweep_scratch(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(DRILL_PREFIX) && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn drill_in(backup: &Path, scratch: &Path) -> Result<DrillReport, StoreError> {
    let fail = |what: String| err(format!("restore drill of {}: {what}", backup.display()));
    let db = scratch.join(DB_FILE);
    let manifest = restore(backup, &db).map_err(|e| fail(e.to_string()))?;

    let (version, tables) = inspect(&db).map_err(|e| fail(e.to_string()))?;
    if version != manifest.schema_version {
        return Err(fail(format!(
            "the restored schema version is {version}, the manifest says {}",
            manifest.schema_version
        )));
    }
    for name in tables.keys().chain(manifest.tables.keys()) {
        if tables.get(name) != manifest.tables.get(name) {
            return Err(fail(format!(
                "table {name} has {:?} rows after the restore, the manifest says {:?}",
                tables.get(name),
                manifest.tables.get(name)
            )));
        }
    }
    check_entry(&db, &manifest.database).map_err(|e| fail(e.to_string()))?;
    for file in &manifest.files {
        let rel = safe_relative(&file.path).map_err(|e| fail(e.to_string()))?;
        check_entry(&scratch.join(rel), file).map_err(|e| fail(e.to_string()))?;
    }
    Ok(DrillReport {
        backup: backup.to_path_buf(),
        created_at: manifest.created_at,
        tables: tables.len(),
        rows: tables.values().sum(),
        files: manifest.files.len(),
    })
}

/// What [`recover`] restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovered {
    pub backup: PathBuf,
    pub restored: Restored,
}

/// Restores the best backup under `root` (see [`restorable`]) as the database
/// `db_path`. `root` may also be one backup folder. Refuses to touch an
/// existing database unless `move_aside` (see [`restore_into`]). Blocking.
pub fn recover(root: &Path, db_path: &Path, move_aside: bool) -> Result<Recovered, StoreError> {
    let (backup, _) = if root.join(MANIFEST).is_file() {
        (root.to_path_buf(), verify(root)?)
    } else {
        restorable(root)?
    };
    let restored = restore_into(&backup, db_path, move_aside)?;
    Ok(Recovered { backup, restored })
}

/// Appends a backup event (`backup.failed`, `backup.drill_passed`,
/// `backup.drill_failed`) to the log. It has no project and no actor.
pub fn record_event(tx: &Transaction<'_>, kind: &str, payload: &Value) -> Result<(), StoreError> {
    crate::projects::emit_as(tx, now_millis(), None, None, "backup", 0, kind, payload)
}

/// When the newest completed backup under `root` was made (ms since epoch).
pub fn newest_created_at(root: &Path) -> Option<i64> {
    let newest = list(root).pop()?;
    let text = std::fs::read(newest.join(MANIFEST)).ok()?;
    serde_json::from_slice::<Manifest>(&text)
        .ok()
        .map(|m| m.created_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Store, auth, now_millis};

    async fn seeded(dir: &Path) -> (Store, PathBuf) {
        let db = dir.join("data").join("a.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = Store::open(&db).unwrap();
        let hash = auth::hash_password("a long enough password").unwrap();
        store
            .write(move |tx| auth::create_owner(tx, now_millis(), "Ada", &hash).map(|_| ()))
            .await
            .unwrap();
        let logs = db.parent().unwrap().join("transcripts");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("1.log"), "hello\n").unwrap();
        std::fs::write(logs.join("2.log"), "world\n").unwrap();
        (store, db)
    }

    #[tokio::test]
    async fn a_backup_taken_while_open_restores_with_the_same_counts() {
        let dir = tempfile::tempdir().unwrap();
        let (store, db) = seeded(dir.path()).await;
        let root = dir.path().join("backups");

        // The store is still open: the backup is online.
        let (folder, manifest) = take(&db, &root).unwrap();
        assert!(folder.join(MANIFEST).is_file());
        assert_eq!(manifest.files.len(), 2);
        assert!(manifest.tables["user"] >= 1, "{:?}", manifest.tables);
        store.close().await;

        let target = dir.path().join("clean").join("restored.db");
        let restored = restore(&folder, &target).unwrap();
        assert_eq!(restored, manifest);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("clean/transcripts/2.log")).unwrap(),
            "world\n"
        );

        // The restored file opens as a normal store and holds the same rows.
        let reopened = Store::open(&target).unwrap();
        let counts = reopened.read(table_counts).await.unwrap();
        reopened.close().await;
        assert_eq!(counts, manifest.tables);
    }

    #[tokio::test]
    async fn restore_refuses_an_existing_target_and_a_damaged_backup() {
        let dir = tempfile::tempdir().unwrap();
        let (store, db) = seeded(dir.path()).await;
        let root = dir.path().join("backups");
        let (folder, _) = take(&db, &root).unwrap();
        store.close().await;

        assert!(restore(&folder, &db).is_err(), "must not overwrite");

        std::fs::write(folder.join("files/transcripts/1.log"), "tampered").unwrap();
        let e = restore(&folder, &dir.path().join("x").join("y.db")).unwrap_err();
        assert!(e.to_string().contains("damaged"), "{e}");
        assert!(!dir.path().join("x").join("y.db").exists());
    }

    #[tokio::test]
    async fn prune_keeps_the_newest_and_leftovers_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let (store, db) = seeded(dir.path()).await;
        let root = dir.path().join("backups");
        let mut made = Vec::new();
        for _ in 0..3 {
            made.push(take(&db, &root).unwrap().0);
        }
        store.close().await;
        std::fs::create_dir_all(root.join(format!("{PREFIX}19700101T000000Z.tmp"))).unwrap();
        assert_eq!(list(&root), made);
        assert_eq!(prune(&root, 2), 1);
        assert_eq!(list(&root), made[1..].to_vec());
        take(&db, &root).unwrap();
        assert!(!root.join(format!("{PREFIX}19700101T000000Z.tmp")).exists());
    }

    fn tamper(folder: &Path) {
        std::fs::write(folder.join("files/transcripts/1.log"), "tampered").unwrap();
    }

    async fn three_backups(dir: &Path) -> (PathBuf, Vec<PathBuf>) {
        let (store, db) = seeded(dir).await;
        let root = dir.join("backups");
        let made = (0..3).map(|_| take(&db, &root).unwrap().0).collect();
        store.close().await;
        (root, made)
    }

    #[tokio::test]
    async fn every_backup_is_verified_from_the_disk_when_it_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let (root, made) = three_backups(dir.path()).await;
        for folder in &made {
            let marker = verification(folder).expect("a marker");
            assert!(marker.verified && marker.error.is_none(), "{marker:?}");
            assert!(marker.at > 0);
        }
        assert_eq!(newest_verified(&root), made.last().cloned());
        // The marker is not part of the manifest, so a backup still verifies with it.
        assert!(verify(&made[0]).is_ok());
    }

    #[tokio::test]
    async fn a_corrupted_backup_is_marked_and_retention_keeps_the_older_verified_one() {
        let dir = tempfile::tempdir().unwrap();
        let (root, made) = three_backups(dir.path()).await;
        tamper(&made[1]);
        tamper(&made[2]);
        for folder in &made[1..] {
            assert!(verify_and_mark(folder).is_err());
            let marker = verification(folder).unwrap();
            assert!(!marker.verified);
            assert!(marker.error.unwrap().contains("damaged"));
        }
        assert_eq!(newest_verified(&root), Some(made[0].clone()));

        // Keeping one would keep only the newest, which is the damaged one.
        assert_eq!(prune(&root, 1), 1);
        assert_eq!(list(&root), vec![made[0].clone(), made[2].clone()]);
        assert!(verify(&made[0]).is_ok(), "the verified one is untouched");
    }

    #[tokio::test]
    async fn restorable_skips_damaged_backups_and_falls_back_to_unmarked_ones() {
        let dir = tempfile::tempdir().unwrap();
        let (root, made) = three_backups(dir.path()).await;
        tamper(&made[2]);
        // The newest carries a passing marker but no longer verifies: it is skipped.
        assert_eq!(restorable(&root).unwrap().0, made[1]);

        // No markers at all: the newest one that verifies.
        for folder in &made {
            std::fs::remove_file(folder.join(VERIFIED)).unwrap();
        }
        assert_eq!(restorable(&root).unwrap().0, made[1]);

        // A backup marked as failed is never chosen, even if it would verify.
        verify_and_mark(&made[2]).unwrap_err();
        std::fs::remove_file(made[1].join(MANIFEST)).unwrap();
        assert_eq!(restorable(&root).unwrap().0, made[0]);

        tamper(&made[0]);
        let e = restorable(&root).unwrap_err().to_string();
        assert!(e.contains("can be restored"), "{e}");
        let e = restorable(&dir.path().join("none"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no backup"), "{e}");
    }

    #[tokio::test]
    async fn the_drill_restores_into_scratch_compares_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let (root, made) = three_backups(dir.path()).await;
        assert_eq!(drill(&dir.path().join("empty")).unwrap(), None);

        let report = drill(&root).unwrap().expect("a report");
        assert_eq!(report.backup, made[2]);
        assert_eq!(report.files, 2);
        assert!(report.rows >= 1 && report.tables > 5);
        let leftovers = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(DRILL_PREFIX))
            .count();
        assert_eq!(leftovers, 0, "the scratch folder is removed");
        assert_eq!(list(&root), made, "the backups are untouched");

        tamper(&made[2]);
        let e = drill(&root).unwrap_err().to_string();
        assert!(e.contains("restore drill") && e.contains("damaged"), "{e}");
        assert!(
            !std::fs::read_dir(&root)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(DRILL_PREFIX)),
            "a failed drill removes its scratch folder too"
        );
    }

    #[tokio::test]
    async fn recover_restores_the_newest_verified_and_never_overwrites_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let (root, made) = three_backups(dir.path()).await;
        tamper(&made[2]);
        verify_and_mark(&made[2]).unwrap_err();

        // The live database is still in place from `seeded`.
        let live = dir.path().join("data").join("a.db");
        let e = recover(&root, &live, false).unwrap_err().to_string();
        assert!(e.contains("already exists"), "{e}");
        assert!(live.is_file());

        let target = dir.path().join("fresh").join("a.db");
        let recovered = recover(&root, &target, false).unwrap();
        assert_eq!(recovered.backup, made[1], "the damaged newest is skipped");
        assert!(recovered.restored.moved_aside.is_none());
        assert!(target.is_file());

        // A single backup folder works as the source too.
        let target = dir.path().join("fresh2").join("a.db");
        assert_eq!(recover(&made[0], &target, false).unwrap().backup, made[0]);
    }

    #[tokio::test]
    async fn moving_aside_keeps_every_old_file_and_a_damaged_backup_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (root, made) = three_backups(dir.path()).await;
        let live = dir.path().join("data").join("a.db");
        let data = live.parent().unwrap().to_path_buf();
        std::fs::write(data.join("a.db-wal"), "wal").unwrap();

        // A damaged backup is refused before anything is moved.
        tamper(&made[2]);
        assert!(restore_into(&made[2], &live, true).is_err());
        assert!(live.is_file() && data.join("transcripts").is_dir());
        assert!(
            !std::fs::read_dir(&data)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("replaced-"))
        );

        let restored = restore_into(&made[0], &live, true).unwrap();
        let aside = restored.moved_aside.expect("the old files were moved");
        assert!(aside.starts_with(&data));
        assert!(aside.join("a.db").is_file());
        assert_eq!(std::fs::read(aside.join("a.db-wal")).unwrap(), b"wal");
        assert_eq!(
            std::fs::read_to_string(aside.join("transcripts/2.log")).unwrap(),
            "world\n"
        );
        assert!(live.is_file());
        assert!(inspect(&live).is_ok());
        assert_eq!(list(&root).len(), 3);
    }

    #[tokio::test]
    async fn backup_outcomes_are_events_the_replay_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let (store, db) = seeded(dir.path()).await;
        for kind in [
            "backup.failed",
            "backup.drill_passed",
            "backup.drill_failed",
        ] {
            store
                .write(move |tx| record_event(tx, kind, &serde_json::json!({"reason": "x"})))
                .await
                .unwrap();
        }
        store.close().await;
        let report = crate::invariants::check_file(&db).unwrap();
        assert!(report.ok(), "{:#?}", report.failed());
    }
}
