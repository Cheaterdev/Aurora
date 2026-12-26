//! A context may only change its own paths: the limit a run starts with, what
//! the run changed outside it, and the gate that keeps such a revision from
//! being approved or integrated.
//!
//! * A run gets a limit when its task's context is not archived, has paths and
//!   has "limit changes to these paths" on: those paths plus the project's
//!   shared ones, fixed for the run. The task's own areas do not extend it.
//! * When the working copy is settled, the changed files outside the limit are
//!   stored on the run. A list cut at [`areas::MAX_CHANGED_PATHS`], or one
//!   that could not be read, cannot be checked and counts as outside.
//! * Integrating a revision brings every earlier revision of its change with
//!   it, so a revision answers for the files of all of them.
//! * The owner can allow one revision, with a reason; a newer one needs its
//!   own decision.
//!
//! # Events
//!
//! * `project.updated` `{shared_paths}` from [`set_shared_paths`]
//! * `gate.overridden` on the task's card from [`override_paths`]

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::areas;
use crate::auth::{Principal, Role};
use crate::changes;
use crate::gates::{
    self, Block, Gate, Lasting, Lift, Operation, Override, Owner, Subject, Verdict,
};
use crate::projects::{Rejection, conflict, emit, get_project, invalid, not_found};
use crate::review_gate::MAX_REASON_CHARS;

/// The name the gate is recorded under.
pub const GATE: &str = "path_limit";

/// A refusal names at most this many files.
const NAMED_FILES: usize = 20;

/// What a run may change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
    /// The context's paths.
    pub paths: Vec<String>,
    /// The project's shared paths.
    pub shared: Vec<String>,
}

impl Limit {
    fn allows(&self, file: &str) -> bool {
        self.paths
            .iter()
            .chain(&self.shared)
            .any(|area| areas::contains(area, file))
    }

    /// What the run's first message says. `under_area`: the folders are given
    /// with the standing part of the message, so they are not repeated here.
    pub fn statement(&self, under_area: bool) -> String {
        let what = if under_area {
            "You may read everything, but changes are limited to the exact paths of your context \
             and the project's shared ones, not every file of the folders named under \"Your \
             area\" (list_project_contexts gives the paths)."
                .to_string()
        } else {
            let folders = |paths: &[String]| areas::folder_summary(paths).join(", ");
            let shared = if self.shared.is_empty() {
                String::new()
            } else {
                format!(
                    "\nShared paths, which you may change too: {}",
                    folders(&self.shared)
                )
            };
            format!(
                "You may read everything, but change only these paths: {}{shared}\n\
                 The limit is by exact path (list_project_contexts gives them).",
                folders(&self.paths)
            )
        };
        format!(
            "## What you may change\n{what}\n\
             A change anywhere else (a rename counts at both its old and new path) keeps your work \
             from being approved or integrated until the owner allows it."
        )
    }
}

/// The project's paths that any context may change.
pub fn shared_paths(conn: &Connection, project_id: i64) -> Result<Vec<String>, StoreError> {
    let raw: String = conn
        .query_row(
            "SELECT shared_paths FROM project WHERE id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("project"))?;
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

/// Replaces the shared paths; the owner only. An unchanged list writes nothing.
pub fn set_shared_paths(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    paths: &[String],
) -> Result<Vec<String>, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can change a project's shared paths".to_string(),
        )
        .into());
    }
    let paths = areas::normalize_all(paths)?;
    areas::check_context_paths(&paths)?;
    let project = get_project(tx, key)?;
    if shared_paths(tx, project.id)? == paths {
        return Ok(paths);
    }
    tx.execute(
        "UPDATE project SET shared_paths = ?1 WHERE id = ?2",
        params![serde_json::to_string(&paths)?, project.id],
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "project",
        project.id,
        "project.updated",
        &json!({ "shared_paths": paths }),
    )?;
    Ok(paths)
}

/// The limit a run of the issue would start with now.
pub fn of_issue(conn: &Connection, issue_id: i64) -> Result<Option<Limit>, StoreError> {
    let area: Option<Option<i64>> = conn
        .query_row(
            "SELECT context_id FROM issue WHERE id = ?1",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?;
    of_area(conn, area.flatten())
}

/// The limit work in the area (a context) has.
pub(crate) fn of_area(conn: &Connection, area: Option<i64>) -> Result<Option<Limit>, StoreError> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT project_id, paths FROM project_context
             WHERE id = ?1 AND archived = 0 AND limit_paths <> 0",
            [area],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((project_id, raw)) = found else {
        return Ok(None);
    };
    let paths: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    if paths.is_empty() {
        return Ok(None);
    }
    Ok(Some(Limit {
        paths,
        shared: shared_paths(conn, project_id)?,
    }))
}

/// The limit the run started with.
pub fn of_run(conn: &Connection, run_id: i64) -> Result<Option<Limit>, StoreError> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT write_limit FROM run WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .flatten()
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?)
}

/// Fixes a new run's limit.
pub(crate) fn keep_for_run(
    tx: &Transaction<'_>,
    run_id: i64,
    area: Option<i64>,
) -> Result<(), StoreError> {
    if let Some(limit) = of_area(tx, area)? {
        tx.execute(
            "UPDATE run SET write_limit = ?1 WHERE id = ?2",
            params![serde_json::to_string(&limit)?, run_id],
        )?;
    }
    Ok(())
}

/// Stores the changed files outside the run's limit, if it has one.
pub(crate) fn record_outside(
    tx: &Transaction<'_>,
    run_id: i64,
    files: &[String],
) -> Result<(), StoreError> {
    let Some(limit) = of_run(tx, run_id)? else {
        return Ok(());
    };
    let outside: Vec<&String> = files.iter().filter(|file| !limit.allows(file)).collect();
    tx.execute(
        "UPDATE run SET outside_paths = ?1 WHERE id = ?2",
        params![serde_json::to_string(&outside)?, run_id],
    )?;
    Ok(())
}

/// An agent may not move a task out of a context that limits it, which would
/// free its next run.
pub(crate) fn check_context_change(
    conn: &Connection,
    actor: &Principal,
    issue_id: i64,
) -> Result<(), StoreError> {
    if actor.role == Role::Agent && of_issue(conn, issue_id)?.is_some() {
        return Err(Rejection::Forbidden(
            "this task's context limits what may be changed; only a person can change the \
             task's context"
                .to_string(),
        )
        .into());
    }
    Ok(())
}

/// The owner's decision for one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Allowed {
    pub by: String,
    pub reason: String,
}

/// What a revision changes outside its limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outside {
    /// Sorted, of this revision and the earlier ones of its change.
    pub files: Vec<String>,
    /// A list of changed files is incomplete, so not all could be checked.
    pub cut: bool,
    pub allowed: Option<Allowed>,
}

impl Outside {
    /// The files in words, for a refusal.
    pub fn named(&self) -> String {
        let mut text = self
            .files
            .iter()
            .take(NAMED_FILES)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        if self.files.len() > NAMED_FILES {
            text.push_str(&format!(" and {} more", self.files.len() - NAMED_FILES));
        }
        if self.cut {
            if !text.is_empty() {
                text.push_str("; ");
            }
            text.push_str("the list of changed files is incomplete");
        }
        text
    }
}

/// `None` when the revision keeps to its limits (or had none).
pub fn of_revision(conn: &Connection, revision_id: i64) -> Result<Option<Outside>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT r.outside_paths, r.changed_paths_cut <> 0
         FROM change_revision v
         JOIN change_revision x ON x.change_id = v.change_id AND x.id <= v.id
         JOIN run r ON r.id = x.run_id
         WHERE v.id = ?1 AND r.write_limit IS NOT NULL",
    )?;
    let rows = stmt
        .query_map([revision_id], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut files = std::collections::BTreeSet::new();
    let mut cut = false;
    for (raw, was_cut) in rows {
        cut |= was_cut;
        if let Some(raw) = raw {
            files.extend(serde_json::from_str::<Vec<String>>(&raw)?);
        }
    }
    if files.is_empty() && !cut {
        return Ok(None);
    }
    let allowed = conn
        .query_row(
            "SELECT u.name, o.reason FROM path_override o JOIN user u ON u.id = o.user_id
             WHERE o.revision_id = ?1",
            [revision_id],
            |row| {
                Ok(Allowed {
                    by: row.get(0)?,
                    reason: row.get(1)?,
                })
            },
        )
        .optional()?;
    Ok(Some(Outside {
        files: files.into_iter().collect(),
        cut,
        allowed,
    }))
}

fn why(conn: &Connection, revision_id: i64) -> Result<Option<String>, StoreError> {
    Ok(of_revision(conn, revision_id)?
        .filter(|outside| outside.allowed.is_none())
        .map(|outside| {
            format!(
                "the revision changes files outside its context's paths: {}; only the owner can \
                 allow it",
                outside.named()
            )
        }))
}

/// Why the revision the run made may not be approved; `None` when it may.
pub(crate) fn refusal_for_run(
    conn: &Connection,
    run_id: i64,
) -> Result<Option<String>, StoreError> {
    let revision: Option<i64> = conn
        .query_row(
            "SELECT id FROM change_revision WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?;
    match revision {
        Some(id) => why(conn, id),
        None => Ok(None),
    }
}

fn newest_revision(conn: &Connection, change_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id FROM change_revision WHERE change_id = ?1 ORDER BY id DESC LIMIT 1",
            [change_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Blocks `integrate` while the newest revision changes files outside its
/// limits and the owner has not allowed it.
pub struct PathLimit;

impl Gate for PathLimit {
    fn name(&self) -> &'static str {
        GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::Integrate
    }

    fn rechecked_on(&self) -> &'static [&'static str] {
        &["change.revision_added", gates::OVERRIDDEN_EVENT]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Change { change_id, .. } = *subject else {
            return Ok(Verdict::Allow);
        };
        let Some(revision_id) = newest_revision(conn, change_id)? else {
            return Ok(Verdict::Allow);
        };
        Ok(match why(conn, revision_id)? {
            None => Verdict::Allow,
            Some(reason) => Verdict::Block(Block {
                reason,
                owner: Owner::Review,
                lasting: Lasting::Permanent,
                lift: Lift::Person,
            }),
        })
    }
}

/// Allows the newest revision of the task's change despite the files outside
/// its limits; the owner only, with a reason. `false` and nothing written when
/// that revision was allowed already. Errors: not the owner (forbidden), no
/// reason or one too long (invalid), no change (not found), a change no longer
/// worked on, or a revision that keeps to its limits (conflict).
pub fn override_paths(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    reason: &str,
) -> Result<bool, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can allow changes outside a context's paths".to_string(),
        )
        .into());
    }
    let reason = reason.trim();
    if reason.is_empty() || reason.chars().count() > MAX_REASON_CHARS {
        return Err(invalid(format!(
            "give a reason of 1 to {MAX_REASON_CHARS} characters"
        )));
    }
    let project = get_project(tx, key)?;
    let change = changes::for_issue(tx, key, number)?.ok_or_else(|| not_found("change"))?;
    if !change.state.is_active() {
        return Err(conflict(format!(
            "the change is {} already",
            change.state.as_str()
        )));
    }
    let revision_id = newest_revision(tx, change.id)?.ok_or_else(|| not_found("revision"))?;
    let outside = of_revision(tx, revision_id)?
        .ok_or_else(|| conflict("the change's newest revision keeps to its paths"))?;
    if outside.allowed.is_some() {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO path_override (change_id, revision_id, user_id, reason, created)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![change.id, revision_id, actor.user_id, reason, now],
    )?;
    gates::record_override(
        tx,
        now,
        actor,
        &Override {
            operation: Operation::Integrate,
            subject: Subject::Change {
                project_id: project.id,
                change_id: change.id,
            },
            gate: GATE,
            lift: Lift::Person,
            reason,
            cause: None,
        },
    )?;
    Ok(true)
}
