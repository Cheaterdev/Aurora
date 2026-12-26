//! Review of artifact revisions: a person approves or rejects the newest
//! revision of an artifact, with comments on a revision.
//!
//! * **State.** A revision is `pending`, `approved` or `rejected`. A new
//!   revision starts `pending` (a revision's state is its own), and the
//!   decisions on earlier revisions stay as history.
//! * **Who counts.** Anyone whose key may write may decide. A person's
//!   decision sets the state. An agent's decision is recorded (and shown as an
//!   agent's) but moves the state only while the project's "agent approvals
//!   count" setting is on, the same setting that governs a change's review.
//! * **Newest only.** Only the newest revision of an artifact takes
//!   decisions. Deciding again the same way with the same reason changes
//!   nothing; a repeated request is also answered by the request log.
//! * **Gate.** The completion policy's `require_artifacts_approved` option
//!   ([`crate::completion`]) holds an agent back from completing a card while
//!   [`unapproved`] names an artifact.
//! * **Comments.** Ordinary comments of the card (body rules, mentions and
//!   events of [`crate::comments`]) that also name the revision; the card's
//!   own discussion leaves them out.
//!
//! A decision and its event are written in one transaction.
//!
//! # Events
//!
//! Entity `issue`, the card's id:
//!
//! * `artifact.revision_decided` `{artifact_id, revision_id, revision,
//!   decision_id, actor_id, actor_kind, decision, counted, from, to}`
//! * `comment.created` as for any comment, with `artifact_revision_id` added.

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::comments::{self, COMMENT_SELECT, Comment, comment_row};
use crate::projects::{emit, get_project, invalid, not_found};
use crate::reviews::{self, ActorKind};

/// The longest reason a decision keeps.
pub const MAX_REASON_CHARS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    Pending,
    Approved,
    Rejected,
}

impl ApprovalState {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalState::Pending => "pending",
            ApprovalState::Approved => "approved",
            ApprovalState::Rejected => "rejected",
        }
    }
}

impl ToSql for ApprovalState {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for ApprovalState {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "pending" => Ok(ApprovalState::Pending),
            "approved" => Ok(ApprovalState::Approved),
            "rejected" => Ok(ApprovalState::Rejected),
            other => Err(FromSqlError::Other(
                format!("approval state {other}").into(),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    Reject,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Approve => "approve",
            Verdict::Reject => "reject",
        }
    }

    fn state(self) -> ApprovalState {
        match self {
            Verdict::Approve => ApprovalState::Approved,
            Verdict::Reject => ApprovalState::Rejected,
        }
    }
}

impl ToSql for Verdict {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for Verdict {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "approve" => Ok(Verdict::Approve),
            "reject" => Ok(Verdict::Reject),
            other => Err(FromSqlError::Other(format!("decision {other}").into())),
        }
    }
}

/// One recorded decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub id: i64,
    pub revision_id: i64,
    pub actor_id: i64,
    pub actor_name: String,
    pub actor_kind: ActorKind,
    pub decision: Verdict,
    pub reason: Option<String>,
    /// Whether it moved the revision's state.
    pub counted: bool,
    pub created: i64,
}

/// The newest revision of an artifact that is not approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unapproved {
    pub artifact_id: i64,
    pub name: String,
    pub revision: i64,
    pub state: ApprovalState,
}

impl Unapproved {
    /// `"name" (revision 2, pending)`.
    pub fn describe(&self) -> String {
        format!(
            "\"{}\" (revision {}, {})",
            self.name,
            self.revision,
            self.state.as_str()
        )
    }
}

/// The artifacts of the card whose newest revision is not approved, oldest
/// artifact first.
pub fn unapproved(conn: &Connection, issue_id: i64) -> Result<Vec<Unapproved>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.name, r.number, r.review_state
         FROM artifact a
         JOIN artifact_revision r ON r.artifact_id = a.id
              AND r.number = (SELECT MAX(x.number) FROM artifact_revision x
                              WHERE x.artifact_id = a.id)
         WHERE a.issue_id = ?1 AND r.review_state <> 'approved'
         ORDER BY a.id",
    )?;
    let rows = stmt
        .query_map([issue_id], |row| {
            Ok(Unapproved {
                artifact_id: row.get(0)?,
                name: row.get(1)?,
                revision: row.get(2)?,
                state: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

struct Found {
    revision_id: i64,
    issue_id: i64,
    artifact_id: i64,
    number: i64,
    newest: bool,
    state: ApprovalState,
}

fn find(
    conn: &Connection,
    project_id: i64,
    artifact_id: i64,
    number: i64,
) -> Result<Found, StoreError> {
    conn.query_row(
        "SELECT r.id, a.issue_id, a.id, r.number, r.review_state,
                r.number = (SELECT MAX(x.number) FROM artifact_revision x
                            WHERE x.artifact_id = a.id)
         FROM artifact_revision r
         JOIN artifact a ON a.id = r.artifact_id
         JOIN issue i ON i.id = a.issue_id
         WHERE a.id = ?1 AND r.number = ?2 AND i.project_id = ?3",
        params![artifact_id, number, project_id],
        |row| {
            Ok(Found {
                revision_id: row.get(0)?,
                issue_id: row.get(1)?,
                artifact_id: row.get(2)?,
                number: row.get(3)?,
                state: row.get(4)?,
                newest: row.get(5)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| not_found("revision"))
}

fn clean_reason(reason: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(invalid(format!(
            "a reason is at most {MAX_REASON_CHARS} characters"
        )));
    }
    Ok(Some(reason.to_string()))
}

/// The decisions on a revision, oldest first.
pub fn decisions(conn: &Connection, revision_id: i64) -> Result<Vec<Decision>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT d.id, d.revision_id, d.actor_id, u.name, d.actor_kind, d.decision, d.reason,
                d.counted, d.created
         FROM artifact_decision d JOIN user u ON u.id = d.actor_id
         WHERE d.revision_id = ?1 ORDER BY d.id",
    )?;
    let rows = stmt
        .query_map([revision_id], |row| {
            Ok(Decision {
                id: row.get(0)?,
                revision_id: row.get(1)?,
                actor_id: row.get(2)?,
                actor_name: row.get(3)?,
                actor_kind: row.get(4)?,
                decision: row.get(5)?,
                reason: row.get(6)?,
                counted: row.get(7)?,
                created: row.get(8)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// What deciding came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decided {
    pub artifact_id: i64,
    pub revision: i64,
    pub state: ApprovalState,
    /// The new decision's id; `None` when it repeated the actor's last one.
    pub decision_id: Option<i64>,
    pub counted: bool,
}

/// Records `actor`'s decision on revision `number` of the artifact. Errors:
/// a read-only key (forbidden), an unknown artifact or revision (not found), a
/// revision that is no longer the newest (conflict), a reason that is too long
/// (invalid).
#[allow(clippy::too_many_arguments)]
pub fn decide(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    artifact_id: i64,
    number: i64,
    verdict: Verdict,
    reason: Option<&str>,
) -> Result<Decided, StoreError> {
    reviews::may_write(actor)?;
    let reason = clean_reason(reason)?;
    let project = get_project(tx, project_key)?;
    let found = find(tx, project.id, artifact_id, number)?;
    if !found.newest {
        return Err(crate::projects::conflict(
            "this is not the newest revision of the artifact; decide on the newest one",
        ));
    }
    let last: Option<(Verdict, Option<String>)> = tx
        .query_row(
            "SELECT decision, reason FROM artifact_decision
             WHERE revision_id = ?1 AND actor_id = ?2 ORDER BY id DESC LIMIT 1",
            params![found.revision_id, actor.user_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if last.is_some_and(|(v, r)| v == verdict && r == reason) {
        return Ok(Decided {
            artifact_id: found.artifact_id,
            revision: found.number,
            state: found.state,
            decision_id: None,
            counted: false,
        });
    }
    let kind = if actor.role == Role::Agent {
        ActorKind::Agent
    } else {
        ActorKind::Person
    };
    let counted = kind == ActorKind::Person || reviews::agent_approvals_count(tx, project.id)?;
    tx.execute(
        "INSERT INTO artifact_decision
             (revision_id, actor_id, actor_kind, decision, reason, counted, created)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            found.revision_id,
            actor.user_id,
            kind.as_str(),
            verdict,
            reason,
            counted,
            now
        ],
    )?;
    let decision_id = tx.last_insert_rowid();
    let to = if counted {
        verdict.state()
    } else {
        found.state
    };
    if to != found.state {
        tx.execute(
            "UPDATE artifact_revision SET review_state = ?1 WHERE id = ?2",
            params![to, found.revision_id],
        )?;
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        found.issue_id,
        "artifact.revision_decided",
        &json!({
            "artifact_id": found.artifact_id,
            "revision_id": found.revision_id,
            "revision": found.number,
            "decision_id": decision_id,
            "actor_id": actor.user_id,
            "actor_kind": kind.as_str(),
            "decision": verdict,
            "counted": counted,
            "from": found.state,
            "to": to,
        }),
    )?;
    Ok(Decided {
        artifact_id: found.artifact_id,
        revision: found.number,
        state: to,
        decision_id: Some(decision_id),
        counted,
    })
}

/// Adds a comment to revision `number` of the artifact. Anyone whose key may
/// write may; the card's discussion does not show it.
pub fn add_comment(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    artifact_id: i64,
    number: i64,
    body: &str,
) -> Result<Comment, StoreError> {
    reviews::may_write(actor)?;
    let body = comments::clean_body(body)?;
    let project = get_project(tx, project_key)?;
    let found = find(tx, project.id, artifact_id, number)?;
    let team_speaks = crate::agents::is_uncalled_team(tx, actor.user_id, now)?;
    comments::insert(
        tx,
        now,
        actor,
        &project,
        found.issue_id,
        None,
        &body,
        None,
        Some(found.revision_id),
        team_speaks,
    )
}

/// The comments on a revision, oldest first.
pub fn list_comments(
    conn: &Connection,
    project_key: &str,
    artifact_id: i64,
    number: i64,
) -> Result<Vec<Comment>, StoreError> {
    let project = get_project(conn, project_key)?;
    let found = find(conn, project.id, artifact_id, number)?;
    let mut stmt = conn.prepare(&format!(
        "{COMMENT_SELECT} WHERE c.artifact_revision_id = ?1 AND c.deleted IS NULL ORDER BY c.id"
    ))?;
    let ids = stmt
        .query_map([found.revision_id], |row| comment_row(row, &project.key))?
        .collect::<Result<Vec<_>, _>>()?;
    ids.into_iter()
        .map(|c| comments::load_comment(conn, &project, c.id))
        .collect()
}
