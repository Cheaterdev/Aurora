//! Where a task stands with validation, and the gate on integration that asks
//! for it.
//!
//! The state is derived, never stored, for the newest revision of the task's
//! change. The checks required of a revision are the definitions that the
//! policy or [an enabled workflow](crate::workflow_checks) makes due for it at
//! the `revision` and `task_completion` triggers; checks
//! left to an initiative's completion or to a manual start are not required of
//! a task. For each, the newest run on that very revision counts, so a newer
//! revision makes an older pass stale.
//!
//! The gate [`ValidationRequired`] guards `integrate` while the project's
//! "validation required before integration" is on (off by default); the owner
//! can override it for one revision, with a reason.
//!
//! # Events
//!
//! * `project.updated` `{require_validation}` from [`set_required`]
//! * `gate.overridden` on the task's card from [`override_validation`]

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::changes;
use crate::gates::{
    self, Block, Gate, Lasting, Lift, Operation, Override, Owner, Subject, Verdict,
};
use crate::projects::{Rejection, conflict, emit, get_project, invalid, not_found};
use crate::review_gate::MAX_REASON_CHARS;
use crate::validation_policy::Trigger;
use crate::validation_triggers;
use crate::workflow_checks;

/// The name the gate is recorded under.
pub const GATE: &str = "validation_required";

const WHO_CAN_LIFT: &str = "only the owner can override it, or turn off \"validation required \
                            before integration\" in the project's settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    NotRequired,
    Pending,
    Passed,
    Failed,
    Inconclusive,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::NotRequired => "not_required",
            Status::Pending => "pending",
            Status::Passed => "passed",
            Status::Failed => "failed",
            Status::Inconclusive => "inconclusive",
        }
    }
}

/// One required definition on the newest revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub definition: String,
    /// Never `not_required`.
    pub state: Status,
    /// The run that says so; `None` when none was queued for the revision.
    pub run_id: Option<i64>,
}

/// A task's validation, apart from its column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Validation {
    pub state: Status,
    /// The newest revision, the one the state is about.
    pub revision_id: Option<i64>,
    pub revision: Option<String>,
    pub checks: Vec<Check>,
    /// The definitions that failed on that revision.
    pub failed: Vec<String>,
    /// An earlier revision that passed a required check, while the newest has
    /// not passed: that pass is stale.
    pub stale_pass: Option<String>,
    /// The project's "validation required before integration".
    pub required_before_integration: bool,
    /// The owner overrode the gate for this revision.
    pub overridden: bool,
}

struct Newest {
    change_id: i64,
    revision_id: i64,
    revision: String,
}

fn newest(conn: &Connection, sql: &str, id: i64) -> Result<Option<Newest>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT c.id, v.id, v.revision FROM change_revision v
                 JOIN change c ON c.id = v.change_id
                 WHERE {sql} ORDER BY v.id DESC LIMIT 1"
            ),
            [id],
            |row| {
                Ok(Newest {
                    change_id: row.get(0)?,
                    revision_id: row.get(1)?,
                    revision: row.get(2)?,
                })
            },
        )
        .optional()?)
}

/// The definitions the workflows require of `work`, by id, and the names a
/// workflow requires that no definition has.
fn required_checks(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    work: &Newest,
) -> Result<(Vec<i64>, BTreeSet<String>), StoreError> {
    if !validation_triggers::has_repository(conn, project_id)? {
        return Ok(Default::default());
    }
    let due_at = |column, id, trigger| {
        validation_triggers::due_for(conn, project_id, issue_id, column, id, trigger, None)
    };
    let mut due = due_at("id", work.revision_id, Trigger::Revision)?;
    for more in due_at("change_id", work.change_id, Trigger::TaskCompletion)? {
        if !due.contains(&more) {
            due.push(more);
        }
    }
    let missing = workflow_checks::layers(conn, project_id, Some(issue_id), None)?
        .into_iter()
        .flat_map(|required| required.missing)
        .collect();
    Ok((due, missing))
}

fn check_of(conn: &Connection, definition: i64, revision_id: i64) -> Result<Check, StoreError> {
    let name: String = conn.query_row(
        "SELECT name FROM test_definition WHERE id = ?1",
        [definition],
        |row| row.get(0),
    )?;
    let run: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, state FROM validation_run
             WHERE definition_id = ?1 AND revision_id = ?2 AND tested IS NULL
             ORDER BY id DESC LIMIT 1",
            params![definition, revision_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let state = match run.as_ref().map(|(_, state)| state.as_str()) {
        Some("passed") => Status::Passed,
        Some("failed") => Status::Failed,
        Some("inconclusive") => Status::Inconclusive,
        _ => Status::Pending,
    };
    Ok(Check {
        definition: name,
        state,
        run_id: run.map(|(id, _)| id),
    })
}

/// The worst of the checks: failed, then inconclusive, then pending.
fn overall(checks: &[Check]) -> Status {
    let any = |state| checks.iter().any(|c| c.state == state);
    if checks.is_empty() {
        Status::NotRequired
    } else if any(Status::Failed) {
        Status::Failed
    } else if any(Status::Inconclusive) {
        Status::Inconclusive
    } else if any(Status::Pending) {
        Status::Pending
    } else {
        Status::Passed
    }
}

fn derive(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    work: Option<Newest>,
) -> Result<Validation, StoreError> {
    let mut found = Validation {
        state: Status::NotRequired,
        revision_id: None,
        revision: None,
        checks: Vec::new(),
        failed: Vec::new(),
        stale_pass: None,
        required_before_integration: required(conn, project_id)?,
        overridden: false,
    };
    let Some(work) = work else {
        return Ok(found);
    };
    let (due, missing) = required_checks(conn, project_id, issue_id, &work)?;
    for &definition in &due {
        found
            .checks
            .push(check_of(conn, definition, work.revision_id)?);
    }
    found
        .checks
        .extend(missing.into_iter().map(|definition| Check {
            definition,
            state: Status::Inconclusive,
            run_id: None,
        }));
    found.state = overall(&found.checks);
    found.failed = found
        .checks
        .iter()
        .filter(|c| c.state == Status::Failed)
        .map(|c| c.definition.clone())
        .collect();
    if !matches!(found.state, Status::Passed | Status::NotRequired) {
        found.stale_pass = conn
            .query_row(
                "SELECT v.revision FROM validation_run r
                 JOIN change_revision v ON v.id = r.revision_id
                 JOIN change c ON c.id = v.change_id
                 WHERE c.issue_id = ?1 AND v.id < ?2 AND r.state = 'passed' AND r.tested IS NULL
                   AND r.definition_id IN (SELECT value FROM json_each(?3))
                 ORDER BY v.id DESC LIMIT 1",
                params![issue_id, work.revision_id, serde_json::to_string(&due)?],
                |row| row.get(0),
            )
            .optional()?;
    }
    found.overridden = overridden(conn, work.revision_id)?;
    found.revision_id = Some(work.revision_id);
    found.revision = Some(work.revision);
    Ok(found)
}

/// The validation of the task `key`-`number`. Not found: no such task.
pub fn for_issue(conn: &Connection, key: &str, number: i64) -> Result<Validation, StoreError> {
    let project = get_project(conn, key)?;
    let issue: i64 = conn
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            params![project.id, number],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("issue"))?;
    let work = newest(conn, "c.issue_id = ?1 AND c.state <> 'abandoned'", issue)?;
    derive(conn, project.id, issue, work)
}

fn of_change(conn: &Connection, project_id: i64, change_id: i64) -> Result<Validation, StoreError> {
    let issue: i64 = conn.query_row(
        "SELECT issue_id FROM change WHERE id = ?1",
        [change_id],
        |row| row.get(0),
    )?;
    let work = newest(conn, "c.id = ?1", change_id)?;
    derive(conn, project_id, issue, work)
}

/// Whether the project asks for passed checks before integration.
pub fn required(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    let on: Option<bool> = conn
        .query_row(
            "SELECT require_validation <> 0 FROM project WHERE id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?;
    on.ok_or_else(|| not_found("project"))
}

/// Turns "validation required before integration" on or off; the owner only.
/// `false` and nothing written when it was so already.
pub fn set_required(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    on: bool,
) -> Result<bool, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can change whether integration needs validation".to_string(),
        )
        .into());
    }
    let project = get_project(tx, key)?;
    if required(tx, project.id)? == on {
        return Ok(false);
    }
    tx.execute(
        "UPDATE project SET require_validation = ?1 WHERE id = ?2",
        params![on, project.id],
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "project",
        project.id,
        "project.updated",
        &json!({ "require_validation": on }),
    )?;
    Ok(true)
}

fn overridden(conn: &Connection, revision_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM validation_override WHERE revision_id = ?1)",
        [revision_id],
        |row| row.get(0),
    )?)
}

/// Why the gate blocks a revision that stands like this; `None` when it lets
/// it through.
fn missing(found: &Validation) -> Option<String> {
    if !found.required_before_integration || found.overridden {
        return None;
    }
    if matches!(found.state, Status::Passed | Status::NotRequired) {
        return None;
    }
    let named = |state| {
        let names: Vec<&str> = found
            .checks
            .iter()
            .filter(|c| c.state == state)
            .map(|c| c.definition.as_str())
            .collect();
        names.join(", ")
    };
    let mut parts = Vec::new();
    for (state, label) in [
        (Status::Failed, "failed"),
        (Status::Inconclusive, "inconclusive"),
        (Status::Pending, "not run yet"),
    ] {
        let names = named(state);
        if !names.is_empty() {
            parts.push(format!("{label}: {names}"));
        }
    }
    let stale = if found.stale_pass.is_some() {
        " (a pass of an earlier revision does not count)"
    } else {
        ""
    };
    Some(format!(
        "the newest revision has not passed validation, {}{stale}",
        parts.join("; ")
    ))
}

/// Blocks `integrate` until the required checks passed on the newest revision.
pub struct ValidationRequired;

impl Gate for ValidationRequired {
    fn name(&self) -> &'static str {
        GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::Integrate
    }

    fn rechecked_on(&self) -> &'static [&'static str] {
        &[
            "validation_run.queued",
            "validation_run.finished",
            "workflow.updated",
            "workflow.enabled",
            "workflow.disabled",
            "workflow.deleted",
            "change.revision_added",
            "project.updated",
            gates::OVERRIDDEN_EVENT,
        ]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Change {
            project_id,
            change_id,
        } = *subject
        else {
            return Ok(Verdict::Allow);
        };
        // Asked first so that a project without the setting pays nothing.
        if !required(conn, project_id)? {
            return Ok(Verdict::Allow);
        }
        let Some(why) = missing(&of_change(conn, project_id, change_id)?) else {
            return Ok(Verdict::Allow);
        };
        Ok(Verdict::Block(Block {
            reason: format!("{why}; {WHO_CAN_LIFT}"),
            owner: Owner::Validation,
            lasting: Lasting::Permanent,
            lift: Lift::Person,
        }))
    }
}

/// Whether the gate blocks the change's newest revision, for a page that offers
/// the override.
pub fn blocks(conn: &Connection, project_id: i64, change_id: i64) -> Result<bool, StoreError> {
    Ok(missing(&of_change(conn, project_id, change_id)?).is_some())
}

/// Lets the newest revision of the task's change be integrated without passed
/// checks; the owner only, with a reason. Records `gate.overridden` on the
/// task's card. `false` and nothing written when that revision was overridden
/// already. Errors: not the owner (forbidden), no reason or one too long
/// (invalid), no change (not found), a change no longer worked on, or one the
/// gate does not block (conflict).
pub fn override_validation(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    reason: &str,
) -> Result<bool, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can integrate a change without its validation".to_string(),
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
    let found = of_change(tx, project.id, change.id)?;
    let revision_id = found.revision_id.ok_or_else(|| not_found("revision"))?;
    if found.overridden {
        return Ok(false);
    }
    if missing(&found).is_none() {
        return Err(conflict("the change's newest revision needs no override"));
    }
    tx.execute(
        "INSERT INTO validation_override (change_id, revision_id, user_id, reason, created)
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
