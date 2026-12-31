//! Integrating a task's change into the project's base branch: the store's
//! half. The provider's half (the conflict check and the one-step move of the
//! branch) runs between [`begin`] and [`finish`], outside any transaction.
//!
//! * **Off by default.** A project allows it with [`set_allowed`] (the owner
//!   only). The [`IntegrationSetting`] gate blocks the `integrate` operation
//!   otherwise; like every gate, its block is asked live and shown in "why
//!   is this blocked" ([`crate::why_blocked`]) once an attempt was blocked.
//! * **Asked for.** A person or a coordinator calls [`begin`]; Aurora itself
//!   does only for a card that passed its review ([`crate::card_review`]).
//! * **Repeat-safe by request id.** [`begin`] keeps one attempt per change
//!   and request id. A repeat of a finished attempt (integrated, or stopped
//!   at a conflict) answers what was recorded and changes nothing; a repeat
//!   of one cut off by a crash or a failure (`pending`, `failed`) goes ahead
//!   again, which the provider allows (a repeat once the branch holds the
//!   work returns its revision). A blocked attempt records only the gate's
//!   decision; nothing else changes.
//! * [`finish`] records the outcome with its events in one transaction:
//!   integrated (the change becomes `integrated`, with the branch's new
//!   revision) or conflict (the change stays as it was, with the files).
//!
//! # Events
//!
//! Entity `change`, project set:
//!
//! * `change.integrated` `{issue_id, number, request_id, target, revision, result}`
//!   with the `change.state_changed` of [`crate::changes::set_state`]
//! * `change.conflicted` `{issue_id, number, request_id, target, revision, files}`
//! * `gate.decided` with operation `integrate`, as for every gate
//! * `project.updated` `{allow_integration}` from [`set_allowed`]

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::changes::{self, ChangeState};
use crate::gates::{self, Block, Blocked, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::projects::{Rejection, conflict, emit, emit_as, get_project, invalid, not_found};

/// The most conflicting files kept for one attempt.
pub const MAX_CONFLICT_FILES: usize = 500;
/// The longest failure message kept.
pub const MAX_MESSAGE_CHARS: usize = 1000;

/// The reason the [`IntegrationSetting`] gate gives.
pub const OFF_REASON: &str = "integration is off for this project; the owner can turn on \
                              \"allow integration\" in the project's settings";

/// Blocks `integrate` while the project does not allow integration.
pub struct IntegrationSetting;

impl Gate for IntegrationSetting {
    fn name(&self) -> &'static str {
        "integration_setting"
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::Integrate
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Change { project_id, .. } = *subject else {
            return Ok(Verdict::Allow);
        };
        if allowed(conn, project_id)? {
            return Ok(Verdict::Allow);
        }
        Ok(Verdict::Block(Block {
            reason: OFF_REASON.to_string(),
            owner: Owner::VersionControl,
            lasting: Lasting::Permanent,
            lift: Lift::Nobody,
        }))
    }
}

/// Whether the project allows integration.
pub fn allowed(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    let on: Option<bool> = conn
        .query_row(
            "SELECT allow_integration <> 0 FROM project WHERE id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?;
    on.ok_or_else(|| not_found("project"))
}

/// The refusal for a caller that may not integrate.
pub const NOT_ALLOWED: &str =
    "only a person or a coordinator agent of this project can integrate a change";

/// Whether `actor` may ask to integrate a change of the project: a person
/// (owner or member), or a registered agent with the role `coordinator` that
/// works in the project. Any other agent, and an extension, may not.
pub fn may_integrate(
    conn: &Connection,
    actor: &Principal,
    project_id: i64,
) -> Result<bool, StoreError> {
    if actor.role != crate::auth::Role::Agent {
        return Ok(true);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent a
             JOIN agent_project ap ON ap.agent_id = a.id AND ap.project_id = ?2
             WHERE a.user_id = ?1 AND a.role = 'coordinator')",
        params![actor.user_id, project_id],
        |row| row.get(0),
    )?)
}

/// Turns the project's "allow integration" setting on or off; the owner
/// only. One `project.updated` event `{allow_integration}` when it changed;
/// `false` and nothing written when it was so already.
pub fn set_allowed(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    on: bool,
) -> Result<bool, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can change whether a project allows integration".to_string(),
        )
        .into());
    }
    let project = get_project(tx, key)?;
    if allowed(tx, project.id)? == on {
        return Ok(false);
    }
    tx.execute(
        "UPDATE project SET allow_integration = ?1 WHERE id = ?2",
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
        &json!({ "allow_integration": on }),
    )?;
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AttemptState {
    /// Begun; the provider's answer is not recorded yet (or the process
    /// stopped before it was).
    Pending,
    Integrated,
    Conflict,
    /// The provider failed; nothing was integrated. A repeat tries again.
    Failed,
}

impl AttemptState {
    pub fn as_str(self) -> &'static str {
        match self {
            AttemptState::Pending => "pending",
            AttemptState::Integrated => "integrated",
            AttemptState::Conflict => "conflict",
            AttemptState::Failed => "failed",
        }
    }

    /// A repeat answers what was recorded.
    pub fn is_final(self) -> bool {
        matches!(self, AttemptState::Integrated | AttemptState::Conflict)
    }
}

impl ToSql for AttemptState {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for AttemptState {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        [
            AttemptState::Pending,
            AttemptState::Integrated,
            AttemptState::Conflict,
            AttemptState::Failed,
        ]
        .into_iter()
        .find(|s| s.as_str() == text)
        .ok_or_else(|| FromSqlError::Other(format!("integration state {text}").into()))
    }
}

/// One request to integrate a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attempt {
    pub id: i64,
    pub change_id: i64,
    pub request_id: String,
    pub requested_by: Option<i64>,
    /// The branch integrated into.
    pub target: String,
    /// The change's revision asked for.
    pub revision: String,
    pub state: AttemptState,
    /// The branch's revision once integrated.
    pub result: Option<String>,
    /// The conflicting files, sorted.
    pub files: Vec<String>,
    /// Why the provider failed.
    pub message: Option<String>,
    pub created: i64,
    pub updated: i64,
}

const ATTEMPT_SELECT: &str = "SELECT id, change_id, request_id, requested_by, target, revision, \
                              state, result, files, message, created, updated \
                              FROM change_integration";

fn attempt_row(row: &Row<'_>) -> rusqlite::Result<Attempt> {
    let files: Option<String> = row.get(8)?;
    Ok(Attempt {
        id: row.get(0)?,
        change_id: row.get(1)?,
        request_id: row.get(2)?,
        requested_by: row.get(3)?,
        target: row.get(4)?,
        revision: row.get(5)?,
        state: row.get(6)?,
        result: row.get(7)?,
        files: files
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default(),
        message: row.get(9)?,
        created: row.get(10)?,
        updated: row.get(11)?,
    })
}

fn attempt(conn: &Connection, id: i64) -> Result<Attempt, StoreError> {
    conn.query_row(
        &format!("{ATTEMPT_SELECT} WHERE id = ?1"),
        [id],
        attempt_row,
    )
    .optional()?
    .ok_or_else(|| not_found("integration"))
}

/// The newest attempt to integrate the change, if any.
pub fn latest(conn: &Connection, change_id: i64) -> Result<Option<Attempt>, StoreError> {
    Ok(conn
        .query_row(
            &format!("{ATTEMPT_SELECT} WHERE change_id = ?1 ORDER BY id DESC LIMIT 1"),
            [change_id],
            attempt_row,
        )
        .optional()?)
}

/// What the provider is asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub attempt: Attempt,
    /// The project's repository on this server.
    pub repo: String,
    /// The change's revisions before the one asked for: integrating must not
    /// leave any of them out.
    pub earlier: Vec<String>,
}

fn revisions_before(change: &changes::Change, revision: &str) -> Vec<String> {
    change
        .revisions
        .iter()
        .take_while(|r| r.revision != revision)
        .map(|r| r.revision.clone())
        .collect()
}

/// What [`begin`] decided.
#[derive(Debug, Clone, PartialEq)]
pub enum Begun {
    /// The request was answered before: the recorded attempt, unchanged.
    Done(Attempt),
    /// A gate blocks it; only the gate's decision was recorded.
    Blocked(Vec<Blocked>),
    /// Ask the provider, then call [`finish`] with its answer.
    Go(Plan),
}

/// The branch a change is integrated into: the project's base branch, else
/// the one the run of the revision started from.
pub fn target_of(
    conn: &Connection,
    project_base: Option<&str>,
    run_id: i64,
) -> Result<Option<String>, StoreError> {
    if let Some(base) = project_base {
        return Ok(Some(base.to_string()));
    }
    let started: Option<Option<String>> = conn
        .query_row("SELECT base_ref FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(started.flatten().filter(|name| !name.is_empty()))
}

/// Starts (or resumes) the request `request_id` to integrate the change of
/// the task `key`-`number` into the project's base branch. Errors: a caller
/// that may not ([`may_integrate`]; forbidden, a repeat too), no task
/// or change (not found), an id that is not a request id, a change that is
/// no longer worked on (conflict), no repository or no base branch to
/// integrate into (invalid).
pub fn begin(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    request_id: &str,
) -> Result<Begun, StoreError> {
    crate::request_log::validate_id(request_id)?;
    let project = get_project(tx, key)?;
    if !may_integrate(tx, actor, project.id)? {
        return Err(Rejection::Forbidden(NOT_ALLOWED.to_string()).into());
    }
    let change = changes::for_issue(tx, key, number)?.ok_or_else(|| not_found("change"))?;
    let earlier: Option<Attempt> = tx
        .query_row(
            &format!("{ATTEMPT_SELECT} WHERE change_id = ?1 AND request_id = ?2"),
            params![change.id, request_id],
            attempt_row,
        )
        .optional()?;
    let repo = || {
        project
            .repo_path
            .clone()
            .ok_or_else(|| invalid("the project has no repository on this server"))
    };
    if let Some(earlier) = earlier {
        if earlier.state.is_final() {
            return Ok(Begun::Done(earlier));
        }
        // Allowed when it began; the provider may have moved the branch
        // already, so it is finished rather than asked about again.
        tx.execute(
            "UPDATE change_integration SET state = ?1, message = NULL, updated = ?2 WHERE id = ?3",
            params![AttemptState::Pending, now, earlier.id],
        )?;
        return Ok(Begun::Go(Plan {
            attempt: attempt(tx, earlier.id)?,
            repo: repo()?,
            earlier: revisions_before(&change, &earlier.revision),
        }));
    }
    if !change.state.is_active() {
        return Err(conflict(format!(
            "the change is {} already",
            change.state.as_str()
        )));
    }
    let decision = gates::evaluate(
        tx,
        Operation::Integrate,
        Subject::Change {
            project_id: project.id,
            change_id: change.id,
        },
    )?;
    gates::record(tx, now, Some(actor.user_id), &decision, None)?;
    if !decision.allowed() {
        return Ok(Begun::Blocked(decision.blocks));
    }
    let repo = repo()?;
    let newest = change
        .revisions
        .last()
        .ok_or_else(|| invalid("the change has no revision to integrate"))?;
    let target = target_of(tx, project.base_branch.as_deref(), newest.run_id)?
        .ok_or_else(|| invalid("the project has no base branch to integrate into"))?;
    tx.execute(
        "INSERT INTO change_integration
             (change_id, request_id, requested_by, target, revision, state, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            change.id,
            request_id,
            actor.user_id,
            target,
            newest.revision,
            AttemptState::Pending,
            now
        ],
    )?;
    Ok(Begun::Go(Plan {
        earlier: revisions_before(&change, &newest.revision),
        attempt: attempt(tx, tx.last_insert_rowid())?,
        repo,
    }))
}

/// The provider's answer to a [`Plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The branch holds the work, at this revision.
    Integrated(String),
    /// Nothing was changed; these files conflict.
    Conflicts(Vec<String>),
    /// Nothing was integrated, for this reason.
    Failed(String),
}

/// Records the provider's answer to the attempt `attempt_id`, with its
/// events. A repeat for an attempt already integrated or at a conflict
/// changes nothing and returns it.
pub fn finish(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    attempt_id: i64,
    outcome: Outcome,
) -> Result<Attempt, StoreError> {
    let found = attempt(tx, attempt_id)?;
    if found.state.is_final() {
        return Ok(found);
    }
    let (state, issue_id, number, project_id): (ChangeState, i64, i64, i64) = tx.query_row(
        "SELECT c.state, c.issue_id, i.number, c.project_id
         FROM change c JOIN issue i ON i.id = c.issue_id WHERE c.id = ?1",
        [found.change_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let event = |kind: &str, extra: serde_json::Value| {
        let mut payload = json!({
            "issue_id": issue_id,
            "number": number,
            "request_id": found.request_id,
            "target": found.target,
            "revision": found.revision,
        });
        if let (Some(map), Some(more)) = (payload.as_object_mut(), extra.as_object()) {
            map.extend(more.clone());
        }
        emit_as(
            tx,
            now,
            actor,
            Some(project_id),
            "change",
            found.change_id,
            kind,
            &payload,
        )
    };
    match outcome {
        Outcome::Integrated(result) => {
            tx.execute(
                "UPDATE change_integration SET state = ?1, result = ?2, message = NULL,
                     updated = ?3 WHERE id = ?4",
                params![AttemptState::Integrated, result, now, attempt_id],
            )?;
            // A change abandoned meanwhile keeps its state; the branch holds
            // the work all the same, and the attempt says so.
            if state.is_active() {
                changes::set_state(tx, now, actor, found.change_id, ChangeState::Integrated)?;
            }
            crate::failpoints::hit(crate::failpoints::Point::IntegrationMidFinish);
            event("change.integrated", json!({ "result": result }))?;
        }
        Outcome::Conflicts(mut files) => {
            files.sort();
            files.dedup();
            files.truncate(MAX_CONFLICT_FILES);
            tx.execute(
                "UPDATE change_integration SET state = ?1, files = ?2, message = NULL,
                     updated = ?3 WHERE id = ?4",
                params![
                    AttemptState::Conflict,
                    serde_json::to_string(&files)?,
                    now,
                    attempt_id
                ],
            )?;
            crate::failpoints::hit(crate::failpoints::Point::IntegrationMidFinish);
            event("change.conflicted", json!({ "files": files }))?;
        }
        Outcome::Failed(message) => {
            let message: String = message.chars().take(MAX_MESSAGE_CHARS).collect();
            tx.execute(
                "UPDATE change_integration SET state = ?1, message = ?2, updated = ?3
                 WHERE id = ?4",
                params![AttemptState::Failed, message, now, attempt_id],
            )?;
        }
    }
    attempt(tx, attempt_id)
}
