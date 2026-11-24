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

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{IntegrityCheck, StoreError, backup::utc_stamp, fsio, integrity, now_millis, platform};

pub const PREFIX: &str = "aurora-backup-";
pub const MANIFEST: &str = "manifest.json";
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

fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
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
        std::fs::rename(&tmp_dir, &final_dir)
            .map_err(|e| io("cannot move into place", &final_dir, e))?;
        platform::sync_dir(dest_root).map_err(|e| io("cannot flush", dest_root, e))?;
        Ok(manifest)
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

/// Restores `backup` as the database `db_path` (and its files beside it).
/// The target must not exist: this builds a fresh data folder and never
/// overwrites one. Files go first and the database last, each renamed into
/// place, so a database file only exists once everything else is there.
/// Blocking.
pub fn restore(backup: &Path, db_path: &Path) -> Result<Manifest, StoreError> {
    let manifest = verify(backup)?;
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

    for file in &manifest.files {
        let rel = safe_relative(&file.path)?;
        let source = backup.join(FILES_DIR).join(&rel);
        let target = data_dir.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io("cannot create", parent, e))?;
        }
        copy_into_place(&source, &target)?;
    }
    for folder in DATA_FOLDERS {
        let dir = data_dir.join(folder);
        if dir.is_dir() {
            platform::sync_dir(&dir).map_err(|e| io("cannot flush", &dir, e))?;
        }
    }
    copy_into_place(&backup.join(DB_FILE), db_path)?;
    platform::sync_dir(&data_dir).map_err(|e| io("cannot flush", &data_dir, e))?;

    let (version, tables) = inspect(db_path)?;
    if version != manifest.schema_version || tables != manifest.tables {
        return Err(err("the restored database does not match the backup"));
    }
    Ok(manifest)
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

/// Deletes all but the newest `keep` completed backups under `root`; returns
/// how many were removed. Only folders this module made are touched.
pub fn prune(root: &Path, keep: usize) -> usize {
    let all = list(root);
    let surplus = all.len().saturating_sub(keep.max(1));
    all.into_iter()
        .take(surplus)
        .filter(|p| std::fs::remove_dir_all(p).is_ok())
        .count()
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
}
