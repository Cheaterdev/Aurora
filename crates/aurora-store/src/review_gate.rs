//! The review gate on integration: a change is joined into the base branch
//! only when its newest revision has an approval ([`reviews::revision_approved`]),
//! unless the project does not ask for one ("require review before
//! integration", on by default) or the owner overrode it for that revision.
//!
//! The gate [`ReviewApproval`] guards the operation `integrate` and reads
//! only; [`override_review`] and [`set_required`] are the acts.
//!
//! # Events
//!
//! * `project.updated` `{require_review}` from [`set_required`]
//! * `gate.overridden` on the task's card from [`override_review`]

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::changes;
use crate::gates::{
    self, Block, Gate, Lasting, Lift, Operation, Override, Owner, Subject, Verdict,
};
use crate::projects::{Rejection, conflict, emit, get_project, invalid, not_found};
use crate::reviews;

/// The name the gate is recorded under.
pub const GATE: &str = "review_approval";

/// The longest reason an override keeps.
pub const MAX_REASON_CHARS: usize = 500;

const WHO_CAN_LIFT: &str = "only the owner can override it, or turn off \"require review before \
                            integration\" in the project's settings";

/// Blocks `integrate` until the change's newest revision is approved.
pub struct ReviewApproval;

impl Gate for ReviewApproval {
    fn name(&self) -> &'static str {
        GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::Integrate
    }

    /// A decision, a new review or revision, or the setting changed.
    fn rechecked_on(&self) -> &'static [&'static str] {
        &[
            "review.opened",
            "review.decision_recorded",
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
        let Some(why) = missing(conn, project_id, change_id)? else {
            return Ok(Verdict::Allow);
        };
        Ok(Verdict::Block(Block {
            reason: format!("{why}; {WHO_CAN_LIFT}"),
            owner: Owner::Review,
            lasting: Lasting::Permanent,
            lift: Lift::Person,
        }))
    }
}

/// Whether the project asks for an approval before integration.
pub fn required(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    let on: Option<bool> = conn
        .query_row(
            "SELECT require_review <> 0 FROM project WHERE id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?;
    on.ok_or_else(|| not_found("project"))
}

/// Turns "require review before integration" on or off; the owner only. One
/// `project.updated` event `{require_review}` when it changed; `false` and
/// nothing written when it was so already.
pub fn set_required(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    on: bool,
) -> Result<bool, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can change whether integration needs a review".to_string(),
        )
        .into());
    }
    let project = get_project(tx, key)?;
    if required(tx, project.id)? == on {
        return Ok(false);
    }
    tx.execute(
        "UPDATE project SET require_review = ?1 WHERE id = ?2",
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
        &json!({ "require_review": on }),
    )?;
    Ok(true)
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

fn overridden(conn: &Connection, revision_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM review_override WHERE revision_id = ?1)",
        [revision_id],
        |row| row.get(0),
    )?)
}

/// Why the change's newest revision may not be integrated yet, in plain
/// words; `None` when it may.
fn missing(
    conn: &Connection,
    project_id: i64,
    change_id: i64,
) -> Result<Option<String>, StoreError> {
    if !required(conn, project_id)? {
        return Ok(None);
    }
    let Some(revision_id) = newest_revision(conn, change_id)? else {
        return Ok(None);
    };
    if overridden(conn, revision_id)? || reviews::revision_approved(conn, revision_id)? {
        return Ok(None);
    }
    let state: Option<String> = conn
        .query_row(
            "SELECT state FROM review WHERE revision_id = ?1",
            [revision_id],
            |row| row.get(0),
        )
        .optional()?;
    let earlier: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM review WHERE change_id = ?1 AND revision_id <> ?2)",
        params![change_id, revision_id],
        |row| row.get(0),
    )?;
    let why = match state.as_deref() {
        Some("rejected") => "the newest revision was rejected in its review".to_string(),
        Some("changes_requested") => {
            "changes were requested on the newest revision and not settled".to_string()
        }
        Some(_) if !reviews::agent_approvals_count(conn, project_id)? => {
            "the newest revision has no approval by a person (an agent's approval does not \
             count in this project)"
                .to_string()
        }
        Some(_) => "the newest revision has no approval yet".to_string(),
        None if earlier => {
            "a newer revision was added after the review and has no review decision yet".to_string()
        }
        None => "the change has not been reviewed: it needs an approval".to_string(),
    };
    Ok(Some(why))
}

/// Where the change's newest revision stands with this gate, for a page that
/// offers the override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// The gate asks nothing more of it.
    Clear,
    /// The gate blocks it, and the owner may override.
    Blocked,
    /// The owner overrode the gate for it.
    Overridden,
}

pub fn standing(
    conn: &Connection,
    project_id: i64,
    change_id: i64,
) -> Result<Standing, StoreError> {
    if required(conn, project_id)?
        && let Some(revision_id) = newest_revision(conn, change_id)?
        && overridden(conn, revision_id)?
    {
        return Ok(Standing::Overridden);
    }
    Ok(match missing(conn, project_id, change_id)? {
        Some(_) => Standing::Blocked,
        None => Standing::Clear,
    })
}

/// Lets the newest revision of the task's change be integrated without the
/// approval the project asks for; the owner only, with a reason. Records
/// `gate.overridden` on the task's card. A newer revision needs its own.
/// `false` and nothing written when that revision was overridden already.
/// Errors: not the owner (forbidden), no reason or one too long (invalid),
/// no change (not found), a change no longer worked on, or one the gate does
/// not block (conflict).
pub fn override_review(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    reason: &str,
) -> Result<bool, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can integrate a change without its approval".to_string(),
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
    if overridden(tx, revision_id)? {
        return Ok(false);
    }
    if missing(tx, project.id, change.id)?.is_none() {
        return Err(conflict("the change's newest revision needs no override"));
    }
    tx.execute(
        "INSERT INTO review_override (change_id, revision_id, user_id, reason, created)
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
