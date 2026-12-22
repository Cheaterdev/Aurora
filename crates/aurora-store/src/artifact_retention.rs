//! Retention of artifact files: which revisions lose their file when a
//! project is over its limits, and the deletion of files nothing uses.
//!
//! A project has a largest total size (its own, else the server's
//! [`crate::artifacts::SETTING_MAX_PROJECT`]) and, optionally, a largest number
//! of revisions per artifact that keep their file. A revision that loses its
//! file keeps its row. Approved revisions and the newest revision of every
//! artifact are never touched.
//!
//! Removal has two steps. [`apply`] marks rows (`file_removed`) with one event
//! each, inside the caller's transaction. [`Store::sweep_artifact_files`] then
//! deletes the files no unmarked row names. A crash between the two leaves
//! files that the next sweep deletes.
//!
//! The sweep runs on the writer thread, so it cannot run between the check an
//! upload makes that its file is there ([`require_file`]) and the commit of
//! its row.
//!
//! Events: `artifact.file_removed` (entity `issue`) `{artifact_id,
//! revision_id, revision, size, sha256, reason}`;
//! `artifact.retention_changed` (entity `project`) `{max_total_bytes,
//! max_revisions}`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::artifacts::{self, Limits, MAX_SETTING_BYTES};
use crate::auth::Principal;
use crate::projects::{Project, Rejection, conflict, emit, get_project, invalid};
use crate::{Store, StoreError, failpoints};

pub const MAX_REVISIONS_SETTING: i64 = 100_000;

/// A project's own limits; `None` means the server's size limit, or no limit
/// on revisions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ProjectRetention {
    pub max_total_bytes: Option<i64>,
    pub max_revisions: Option<i64>,
}

/// A change to a project's limits: `None` leaves a value alone, `0` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionChange {
    pub max_total_bytes: Option<i64>,
    pub max_revisions: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    TooManyRevisions,
    OverSize,
}

/// A revision that retention removes, or would remove.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Doomed {
    pub artifact_id: i64,
    pub artifact: String,
    /// The card, like `TRK-1`.
    pub issue: String,
    pub revision: i64,
    pub revision_id: i64,
    pub size: i64,
    pub sha256: String,
    pub reason: Reason,
    #[serde(skip)]
    issue_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetentionStatus {
    pub settings: ProjectRetention,
    /// The total size limit in effect.
    pub max_total_bytes: i64,
    /// Bytes of revisions that still have their file.
    pub used_bytes: i64,
    pub would_free_bytes: i64,
    /// What a pass would remove now, in the order of removal.
    pub would_remove: Vec<Doomed>,
}

/// A revision that has a file.
struct Held {
    doomed: Doomed,
    protected: bool,
}

pub fn project_retention(
    conn: &Connection,
    project_id: i64,
) -> Result<ProjectRetention, StoreError> {
    Ok(conn
        .query_row(
            "SELECT max_total_bytes, max_revisions FROM artifact_retention WHERE project_id = ?1",
            [project_id],
            |row| {
                Ok(ProjectRetention {
                    max_total_bytes: row.get(0)?,
                    max_revisions: row.get(1)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

/// The size limits in effect for one project.
pub fn limits_for(conn: &Connection, project_id: i64) -> Result<Limits, StoreError> {
    let server = artifacts::limits(conn)?;
    Ok(Limits {
        max_project_bytes: project_retention(conn, project_id)?
            .max_total_bytes
            .unwrap_or(server.max_project_bytes),
        ..server
    })
}

/// Every revision of the project that has a file, in the order in which they
/// would be removed for size: completed cards first, then the oldest.
fn held(conn: &Connection, project: &Project) -> Result<Vec<Held>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.name, i.number, i.id, r.number, r.id, r.size, r.sha256,
                r.review_state = 'approved'
                  OR r.number = (SELECT MAX(m.number) FROM artifact_revision m
                                 WHERE m.artifact_id = a.id)
         FROM artifact_revision r
         JOIN artifact a ON a.id = r.artifact_id
         JOIN issue i ON i.id = a.issue_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE i.project_id = ?1 AND r.storage = 'file' AND r.file_removed IS NULL
         ORDER BY c.state_type <> 'completed', r.created, r.id",
    )?;
    let rows = stmt.query_map([project.id], |row| {
        let number: i64 = row.get(2)?;
        Ok(Held {
            doomed: Doomed {
                artifact_id: row.get(0)?,
                artifact: row.get(1)?,
                issue: format!("{}-{number}", project.key),
                issue_id: row.get(3)?,
                revision: row.get(4)?,
                revision_id: row.get(5)?,
                size: row.get(6)?,
                sha256: row.get(7)?,
                reason: Reason::OverSize,
            },
            protected: row.get(8)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// What a pass would remove: first what is over the number of revisions of its
/// artifact, then what is still over the total size.
fn plan(conn: &Connection, project: &Project) -> Result<Vec<Doomed>, StoreError> {
    let held = held(conn, project)?;
    let max_bytes = limits_for(conn, project.id)?.max_project_bytes;
    let mut taken = HashSet::new();
    let mut found = Vec::new();
    let mut used = held
        .iter()
        .fold(0_i64, |sum, h| sum.saturating_add(h.doomed.size));
    if let Some(max) = project_retention(conn, project.id)?.max_revisions {
        let mut count: HashMap<i64, i64> = HashMap::new();
        for h in &held {
            *count.entry(h.doomed.artifact_id).or_default() += 1;
        }
        let mut oldest_first: Vec<&Held> = held.iter().filter(|h| !h.protected).collect();
        oldest_first.sort_by_key(|h| (h.doomed.artifact_id, h.doomed.revision));
        for h in oldest_first {
            let left = count.entry(h.doomed.artifact_id).or_default();
            if *left > max {
                *left -= 1;
                used -= h.doomed.size;
                taken.insert(h.doomed.revision_id);
                found.push(Doomed {
                    reason: Reason::TooManyRevisions,
                    ..h.doomed.clone()
                });
            }
        }
    }
    for h in &held {
        if used <= max_bytes {
            break;
        }
        if !h.protected && !taken.contains(&h.doomed.revision_id) {
            used -= h.doomed.size;
            found.push(h.doomed.clone());
        }
    }
    Ok(found)
}

/// Why `size` more bytes cannot fit even after retention, or `None`.
/// `replaces` is the artifact that gets a new revision, whose newest one then
/// stops being protected for being the newest.
pub fn check_room(
    conn: &Connection,
    project_key: &str,
    size: i64,
    replaces: Option<i64>,
) -> Result<Option<String>, StoreError> {
    let project = get_project(conn, project_key)?;
    let limits = limits_for(conn, project.id)?;
    let kept: i64 = conn.query_row(
        "SELECT COALESCE(SUM(r.size), 0) FROM artifact_revision r
         JOIN artifact a ON a.id = r.artifact_id
         JOIN issue i ON i.id = a.issue_id
         WHERE i.project_id = ?1 AND r.file_removed IS NULL
           AND (r.review_state = 'approved'
                OR (a.id IS NOT ?2
                    AND r.number = (SELECT MAX(m.number) FROM artifact_revision m
                                    WHERE m.artifact_id = a.id)))",
        params![project.id, replaces],
        |row| row.get(0),
    )?;
    Ok(artifacts::size_refusal(&limits, kept, size))
}

/// What the settings page and the API show, with the dry run.
pub fn status(conn: &Connection, project_key: &str) -> Result<RetentionStatus, StoreError> {
    let project = get_project(conn, project_key)?;
    let would_remove = plan(conn, &project)?;
    Ok(RetentionStatus {
        settings: project_retention(conn, project.id)?,
        max_total_bytes: limits_for(conn, project.id)?.max_project_bytes,
        used_bytes: artifacts::project_usage(conn, project.id)?,
        would_free_bytes: would_remove.iter().map(|d| d.size).sum(),
        would_remove,
    })
}

/// Sets a project's limits; only an owner may. Nothing is removed by this.
pub fn change(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    change: &RetentionChange,
) -> Result<RetentionStatus, StoreError> {
    owner(actor)?;
    let project = get_project(tx, project_key)?;
    let old = project_retention(tx, project.id)?;
    let value = |new: Option<i64>, old: Option<i64>, max: i64, what: &str| match new {
        None => Ok(old),
        Some(0) => Ok(None),
        Some(n) if (1..=max).contains(&n) => Ok(Some(n)),
        Some(_) => Err(invalid(format!("{what} must be from 1 to {max}, or 0"))),
    };
    let new = ProjectRetention {
        max_total_bytes: value(
            change.max_total_bytes,
            old.max_total_bytes,
            MAX_SETTING_BYTES,
            "max_total_bytes",
        )?,
        max_revisions: value(
            change.max_revisions,
            old.max_revisions,
            MAX_REVISIONS_SETTING,
            "max_revisions",
        )?,
    };
    if new != old {
        tx.execute(
            "INSERT INTO artifact_retention (project_id, max_total_bytes, max_revisions, updated)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (project_id) DO UPDATE SET max_total_bytes = excluded.max_total_bytes,
                 max_revisions = excluded.max_revisions, updated = excluded.updated",
            params![project.id, new.max_total_bytes, new.max_revisions, now],
        )?;
        emit(
            tx,
            now,
            actor,
            project.id,
            "project",
            project.id,
            "artifact.retention_changed",
            &json!(new),
        )?;
    }
    status(tx, project_key)
}

/// Marks what [`status`] lists as removed. Running it again finds nothing.
pub fn apply(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
) -> Result<Vec<Doomed>, StoreError> {
    let doomed = plan(tx, project)?;
    for d in &doomed {
        tx.execute(
            "UPDATE artifact_revision SET file_removed = ?1 WHERE id = ?2",
            params![now, d.revision_id],
        )?;
        emit(
            tx,
            now,
            actor,
            project.id,
            "issue",
            d.issue_id,
            "artifact.file_removed",
            &json!({
                "artifact_id": d.artifact_id,
                "revision_id": d.revision_id,
                "revision": d.revision,
                "size": d.size,
                "sha256": d.sha256,
                "reason": d.reason,
            }),
        )?;
    }
    Ok(doomed)
}

/// The "free space now" action of an owner. The files go with the next
/// [`Store::sweep_artifact_files`].
pub fn free_now(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
) -> Result<Vec<Doomed>, StoreError> {
    owner(actor)?;
    let project = get_project(tx, project_key)?;
    apply(tx, now, actor, &project)
}

fn owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only an owner can change retention or free space".into()).into())
    }
}

/// Refuses a row for a file that a sweep removed after it was stored.
pub fn require_file(folder: &Path, sha256: &str) -> Result<(), StoreError> {
    if artifacts::file_path(folder, sha256)?.is_file() {
        Ok(())
    } else {
        Err(conflict(
            "the stored file was removed meanwhile; send it again",
        ))
    }
}

/// Deletes the files that only removed revisions name. A file that cannot be
/// deleted stays for the next pass. Returns how many went.
fn sweep(conn: &Connection, folder: &Path) -> Result<usize, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT r.sha256 FROM artifact_revision r
         WHERE r.file_removed IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM artifact_revision l
                           WHERE l.sha256 = r.sha256 AND l.file_removed IS NULL)",
    )?;
    let hashes = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut deleted = 0;
    for sha256 in hashes {
        let path = artifacts::file_path(folder, &sha256)?;
        if !path.is_file() {
            continue;
        }
        failpoints::hit(failpoints::Point::ArtifactBeforeDelete);
        if std::fs::remove_file(&path).is_ok() {
            deleted += 1;
        }
    }
    Ok(deleted)
}

impl Store {
    /// Deletes artifact files that retention marked and nothing else uses.
    /// Safe to repeat.
    pub async fn sweep_artifact_files(&self) -> Result<usize, StoreError> {
        let db = self.path().to_path_buf();
        self.write_background(move |tx| sweep(tx, &artifacts::folder(tx, &db)?))
            .await
    }
}
