//! A task's change: the work on one task as the version-control provider holds
//! it, independent of any one run, with the revisions runs added to it.
//!
//! * A change has a provider (`git` for every working copy today), an
//!   identifier in that provider (for git, the branch of the run that made
//!   it) and a state: `open`, `published`, `integrated` or `abandoned`. A
//!   task has at most one change that is `open` or `published`; the other two
//!   states are final, and the next run with work starts a new change.
//! * A revision is never changed once written: the provider's revision id,
//!   the run that made it, when, and a summary of the files changed since that
//!   run's base (for a run that continued the change, the change's base).
//!   A run adds at most one revision, and a change holds a provider revision
//!   at most once, so a repeated run end adds nothing.
//! * Only the end of a run writes a change ([`record_run_end`], inside the
//!   transaction that settles the run's working copy), and [`set_state`]
//!   moves one between states. A run that ended with work only left
//!   uncommitted (the head did not move) adds no revision.
//! * A revision added to a change whose newest review has reviewers opens
//!   the new revision's review in the same transaction
//!   ([`crate::reviews`]).
//! * Runs from before migration 78 have no change; nothing is backfilled.
//!
//! # Events
//!
//! Entity `change`, project set, actor the agent's user (the run end) or the
//! caller ([`set_state`]):
//!
//! * `change.created` `{issue_id, number, provider, identifier, state}`
//! * `change.revision_added` `{issue_id, number, revision_id, revision, run_id, files_changed}`
//! * `change.state_changed` `{issue_id, number, from, to}`

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::areas;
use crate::failpoints::{self, Point};
use crate::outcome::MAX_SUBJECT_CHARS;
use crate::projects::{emit_as, get_project, invalid, not_found};
use crate::runs::WorktreeEnd;

/// The provider of every working copy the runner and the workers make today.
pub const GIT: &str = "git";

/// The longest provider revision id that is stored.
pub const MAX_REVISION_CHARS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeState {
    Open,
    Published,
    Integrated,
    Abandoned,
}

impl ChangeState {
    pub const ALL: [ChangeState; 4] = [
        ChangeState::Open,
        ChangeState::Published,
        ChangeState::Integrated,
        ChangeState::Abandoned,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ChangeState::Open => "open",
            ChangeState::Published => "published",
            ChangeState::Integrated => "integrated",
            ChangeState::Abandoned => "abandoned",
        }
    }

    pub fn parse(text: &str) -> Option<ChangeState> {
        ChangeState::ALL.into_iter().find(|s| s.as_str() == text)
    }

    /// Still being worked on: runs add revisions to it.
    pub fn is_active(self) -> bool {
        matches!(self, ChangeState::Open | ChangeState::Published)
    }

    fn may_become(self, to: ChangeState) -> bool {
        match (self, to) {
            (ChangeState::Open, ChangeState::Published) => true,
            (from, ChangeState::Integrated | ChangeState::Abandoned) => from.is_active(),
            _ => false,
        }
    }
}

impl ToSql for ChangeState {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for ChangeState {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        ChangeState::parse(text)
            .ok_or_else(|| FromSqlError::Other(format!("change state {text}").into()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Revision {
    pub id: i64,
    /// The provider's revision id (for git, the commit).
    pub revision: String,
    pub run_id: i64,
    /// Unix milliseconds.
    pub created: i64,
    pub files_changed: i64,
    /// Repository-relative paths the run changed, at most
    /// [`areas::MAX_CHANGED_PATHS`].
    pub files: Vec<String>,
    pub files_cut: bool,
    pub subject: Option<String>,
    /// The revision the run started from (its base), when recorded.
    pub base: Option<String>,
    /// A worker made it, so its revisions may be on that worker only.
    pub remote: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub id: i64,
    pub project: String,
    pub number: i64,
    pub provider: String,
    pub identifier: String,
    pub state: ChangeState,
    pub created: i64,
    pub updated: i64,
    /// Oldest first.
    pub revisions: Vec<Revision>,
}

/// A provider revision id worth storing: printable, no spaces, bounded.
fn usable_revision(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_REVISION_CHARS
        && text.chars().all(|c| c.is_ascii_graphic())
}

/// Adds the revision a finished run made to its task's change, creating the
/// change when the task has none being worked on. Called inside the
/// transaction that settles the run's working copy, so the revision, the
/// change and their events commit with the end of the run. `None` when the
/// run left no new revision (no commit, no working copy, or already
/// recorded). Data a worker reported that does not look like a revision is
/// passed over rather than failing the end of the run.
pub(crate) fn record_run_end(
    tx: &Transaction<'_>,
    run_id: i64,
    end: &WorktreeEnd,
    review: bool,
) -> Result<Option<i64>, StoreError> {
    let Some(evidence) = end.evidence.as_ref() else {
        return Ok(None);
    };
    let revision = evidence.head.trim();
    if !end.has_changes || !evidence.head_moved || !usable_revision(revision) {
        return Ok(None);
    }
    type RunRow = (i64, i64, i64, Option<String>, i64, i64);
    let (issue_id, number, project_id, branch, at, actor): RunRow = tx.query_row(
        "SELECT r.issue_id, i.number, r.project_id, r.branch,
                COALESCE(r.finished, r.created), a.user_id
         FROM run r JOIN issue i ON i.id = r.issue_id JOIN agent a ON a.id = r.agent_id
         WHERE r.id = ?1",
        [run_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    let Some(branch) = branch.filter(|b| !b.is_empty()) else {
        return Ok(None);
    };
    let recorded: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM change_revision WHERE run_id = ?1)",
        [run_id],
        |row| row.get(0),
    )?;
    if recorded {
        return Ok(None);
    }
    let active: Option<i64> = tx
        .query_row(
            "SELECT id FROM change WHERE issue_id = ?1 AND state IN ('open', 'published')",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?;
    let (change_id, created) = match active {
        Some(id) => (id, false),
        None => {
            tx.execute(
                "INSERT INTO change (issue_id, project_id, provider, identifier, state, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![issue_id, project_id, GIT, branch, ChangeState::Open, at],
            )?;
            (tx.last_insert_rowid(), true)
        }
    };
    let held: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM change_revision WHERE change_id = ?1 AND revision = ?2)",
        params![change_id, revision],
        |row| row.get(0),
    )?;
    if held {
        return Ok(None);
    }
    let files_changed = crate::runs::files_in(end.files.len(), end.changed_files);
    let subject = evidence
        .last_subject
        .as_deref()
        .map(|s| s.chars().take(MAX_SUBJECT_CHARS).collect::<String>());
    tx.execute(
        "INSERT INTO change_revision
             (change_id, run_id, revision, created, files_changed, files, files_cut, subject)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            change_id,
            run_id,
            revision,
            at,
            files_changed,
            if end.files.is_empty() {
                None
            } else {
                areas::encode_paths(&end.files)
            },
            end.files_cut || end.files.len() > areas::MAX_CHANGED_PATHS,
            subject
        ],
    )?;
    let revision_id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE change SET updated = ?1 WHERE id = ?2",
        params![at, change_id],
    )?;
    failpoints::hit(Point::ChangeMidWrite);
    if created {
        emit_as(
            tx,
            at,
            Some(actor),
            Some(project_id),
            "change",
            change_id,
            "change.created",
            &json!({
                "issue_id": issue_id,
                "number": number,
                "provider": GIT,
                "identifier": branch,
                "state": ChangeState::Open,
            }),
        )?;
    }
    emit_as(
        tx,
        at,
        Some(actor),
        Some(project_id),
        "change",
        change_id,
        "change.revision_added",
        &json!({
            "issue_id": issue_id,
            "number": number,
            "revision_id": revision_id,
            "revision": revision,
            "run_id": run_id,
            "files_changed": files_changed,
        }),
    )?;
    if !created && review {
        crate::reviews::open_for_new_revision(tx, at, change_id, revision_id)?;
    }
    Ok(Some(revision_id))
}

/// Moves a change to `to`: `open` to `published`, `open` or `published` to
/// `integrated` or `abandoned`. `false` when it is in `to` already (a repeat).
pub fn set_state(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    change_id: i64,
    to: ChangeState,
) -> Result<bool, StoreError> {
    let found: Option<(ChangeState, i64, i64, i64)> = tx
        .query_row(
            "SELECT c.state, c.issue_id, i.number, c.project_id
             FROM change c JOIN issue i ON i.id = c.issue_id WHERE c.id = ?1",
            [change_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((from, issue_id, number, project_id)) = found else {
        return Err(not_found("change"));
    };
    if from == to {
        return Ok(false);
    }
    if !from.may_become(to) {
        return Err(invalid(format!(
            "a {} change cannot become {}",
            from.as_str(),
            to.as_str()
        )));
    }
    tx.execute(
        "UPDATE change SET state = ?1, updated = ?2 WHERE id = ?3",
        params![to, now, change_id],
    )?;
    emit_as(
        tx,
        now,
        actor,
        Some(project_id),
        "change",
        change_id,
        "change.state_changed",
        &json!({ "issue_id": issue_id, "number": number, "from": from, "to": to }),
    )?;
    Ok(true)
}

fn revision_row(row: &Row<'_>) -> rusqlite::Result<Revision> {
    let files: Option<String> = row.get(5)?;
    let files: Vec<String> = files
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    Ok(Revision {
        id: row.get(0)?,
        revision: row.get(1)?,
        run_id: row.get(2)?,
        created: row.get(3)?,
        // Stored revisions may hold the uncommitted count only.
        files_changed: crate::runs::files_in(files.len(), row.get(4)?),
        files,
        files_cut: row.get(6)?,
        subject: row.get(7)?,
        base: row.get(8)?,
        remote: row.get(9)?,
    })
}

fn revisions(conn: &Connection, change_id: i64) -> Result<Vec<Revision>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT v.id, v.revision, v.run_id, v.created, v.files_changed, v.files, v.files_cut,
                v.subject, r.base_commit, r.worker_id IS NOT NULL
         FROM change_revision v LEFT JOIN run r ON r.id = v.run_id
         WHERE v.change_id = ?1 ORDER BY v.id",
    )?;
    let rows = stmt.query_map([change_id], revision_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The change of a task: the one being worked on, else the newest. `None`
/// when the task has none (also for tasks whose runs predate changes).
pub fn for_issue(conn: &Connection, key: &str, number: i64) -> Result<Option<Change>, StoreError> {
    let project = get_project(conn, key)?;
    let issue_id: i64 = conn
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            params![project.id, number],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("issue"))?;
    let found = conn
        .query_row(
            "SELECT id, provider, identifier, state, created, updated FROM change
             WHERE issue_id = ?1
             ORDER BY state IN ('open', 'published') DESC, id DESC LIMIT 1",
            [issue_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, ChangeState>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((id, provider, identifier, state, created, updated)) = found else {
        return Ok(None);
    };
    Ok(Some(Change {
        id,
        project: project.key,
        number,
        provider,
        identifier,
        state,
        created,
        updated,
        revisions: revisions(conn, id)?,
    }))
}
