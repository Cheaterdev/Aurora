//! Reviews of a task's change. A review belongs to one revision of the change;
//! reviewers (people or agents) are asked for it and record decisions on it.
//!
//! * **Approvals never carry over.** A review is of one revision, so a new
//!   revision starts a new review with no decisions. When a run adds a
//!   revision to a change whose newest review has reviewers, Aurora opens the
//!   review of the new revision itself, with the same reviewers
//!   ([`open_for_new_revision`], inside the run's end).
//! * **State.** Each actor's newest decision counts. `rejected` once anyone
//!   rejected (final: no more decisions); else `changes_requested` while any
//!   actor's newest decision asks for changes; else `approved` once a
//!   *person* approved; else `open`. An agent's approval is recorded and
//!   counted ([`Review::agent_approvals`]) but never makes a review approved.
//! * **Who decides.** Approve or request changes: a requested reviewer, or the
//!   owner. Reject: the owner, or a person member with write access. Nobody
//!   approves a revision whose run they made (the run's agent), and only the
//!   owner approves one whose run they started. Only the review of the newest revision of a change still being worked
//!   on takes decisions.
//! * **Person or agent.** Every reviewer and decision stores its user's own
//!   kind; the database refuses one stored with another kind.
//! * **Agent approvals.** The project setting "agent approvals count" (off by
//!   default, the owner's) decides whether [`revision_approved`] accepts an
//!   agent's approval; a review's own state never does, and an agent's
//!   approval is always shown as an agent's.
//! * Every change is written with its event in one transaction. Opening a
//!   review twice, or requesting the same reviewer twice, changes nothing;
//!   a repeated decision request is answered by the request log.
//!
//! # Events
//!
//! Entity `review`, project set:
//!
//! * `review.opened` `{issue_id, number, change_id, revision_id, revision, reviewers, automatic}`
//!   (`reviewers` the user ids carried over from the change's previous review)
//! * `review.reviewer_requested` `{issue_id, number, change_id, user_id, kind}`
//! * `review.decision_recorded` `{issue_id, number, change_id, decision_id, actor_id, actor_kind, decision, from, to}`
//!
//! Entity `project`: `project.updated` `{agent_approvals_count}` from
//! [`set_agent_approvals_count`].

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::failpoints::{self, Point};
use crate::projects::{Rejection, conflict, emit, emit_as, get_project, invalid, not_found};

/// The longest note a decision keeps.
pub const MAX_NOTE_CHARS: usize = 2000;

macro_rules! text_enum {
    ($name:ident, $what:literal, { $($variant:ident => $text:literal),+ $(,)? }) => {
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn parse(text: &str) -> Option<$name> {
                $name::ALL.iter().copied().find(|v| v.as_str() == text)
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                self.as_str().to_sql()
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                let text = value.as_str()?;
                $name::parse(text)
                    .ok_or_else(|| FromSqlError::Other(format!(concat!($what, " {}"), text).into()))
            }
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Open,
    Approved,
    ChangesRequested,
    Rejected,
}

text_enum!(ReviewState, "review state", {
    Open => "open",
    Approved => "approved",
    ChangesRequested => "changes_requested",
    Rejected => "rejected",
});

/// What a decision says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    RequestChanges,
    Reject,
}

text_enum!(Verdict, "review decision", {
    Approve => "approve",
    RequestChanges => "request_changes",
    Reject => "reject",
});

/// Whether a reviewer or the maker of a decision is a person or an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActorKind {
    Person,
    Agent,
}

text_enum!(ActorKind, "actor kind", {
    Person => "person",
    Agent => "agent",
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reviewer {
    pub user_id: i64,
    pub name: String,
    pub kind: ActorKind,
    pub requested_by: Option<i64>,
    /// Unix milliseconds.
    pub requested: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub id: i64,
    pub actor_id: i64,
    pub actor_name: String,
    pub actor_kind: ActorKind,
    pub decision: Verdict,
    pub note: Option<String>,
    /// Unix milliseconds.
    pub created: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Review {
    pub id: i64,
    pub change_id: i64,
    /// The change revision's row id (`revisions[].id` of the change).
    pub revision_id: i64,
    /// The provider's revision id.
    pub revision: String,
    pub state: ReviewState,
    /// `None` when Aurora opened it for a new revision.
    pub opened_by: Option<i64>,
    pub created: i64,
    pub updated: i64,
    /// The review of the newest revision of a change still being worked on:
    /// the only one that takes decisions.
    pub current: bool,
    /// People whose newest decision approves.
    pub person_approvals: i64,
    /// Agents whose newest decision approves; never counted as a person's.
    pub agent_approvals: i64,
    pub reviewers: Vec<Reviewer>,
    /// Oldest first.
    pub decisions: Vec<Decision>,
}

/// The kind stored for a user: `agent` for an agent's user, else `person`.
fn kind_of(conn: &Connection, user_id: i64) -> Result<Option<(ActorKind, bool)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT role, disabled <> 0 FROM user WHERE id = ?1",
            [user_id],
            |row| {
                let role: Role = row.get(0)?;
                let kind = if role == Role::Agent {
                    ActorKind::Agent
                } else {
                    ActorKind::Person
                };
                Ok((kind, row.get(1)?))
            },
        )
        .optional()?)
}

/// What the rules need to know about a review.
pub(crate) struct Found {
    pub(crate) id: i64,
    pub(crate) change_id: i64,
    pub(crate) revision_id: i64,
    pub(crate) revision: String,
    pub(crate) run_id: i64,
    pub(crate) state: ReviewState,
    pub(crate) project_id: i64,
    pub(crate) issue_id: i64,
    pub(crate) number: i64,
    pub(crate) current: bool,
}

/// The newest revision of the change, and whether the change is still being
/// worked on.
const CURRENT_SQL: &str = "c.state IN ('open', 'published')
     AND v.id = (SELECT MAX(id) FROM change_revision WHERE change_id = c.id)";

fn issue_of(conn: &Connection, key: &str, number: i64) -> Result<(i64, i64), StoreError> {
    let project = get_project(conn, key)?;
    let issue_id: i64 = conn
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            params![project.id, number],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("issue"))?;
    Ok((project.id, issue_id))
}

pub(crate) fn find(
    conn: &Connection,
    key: &str,
    number: i64,
    review_id: i64,
) -> Result<Found, StoreError> {
    let (project_id, issue_id) = issue_of(conn, key, number)?;
    conn.query_row(
        &format!(
            "SELECT r.id, r.change_id, r.revision_id, v.revision, v.run_id, r.state,
                    ({CURRENT_SQL})
             FROM review r JOIN change c ON c.id = r.change_id
             JOIN change_revision v ON v.id = r.revision_id
             WHERE r.id = ?1 AND c.issue_id = ?2"
        ),
        params![review_id, issue_id],
        |row| {
            Ok(Found {
                id: row.get(0)?,
                change_id: row.get(1)?,
                revision_id: row.get(2)?,
                revision: row.get(3)?,
                run_id: row.get(4)?,
                state: row.get(5)?,
                project_id,
                issue_id,
                number,
                current: row.get(6)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| not_found("review"))
}

pub(crate) fn may_write(actor: &Principal) -> Result<(), StoreError> {
    if actor.scope.allows_writes() {
        return Ok(());
    }
    Err(Rejection::Forbidden("this key is read-only; reviews need write access".into()).into())
}

/// An agent acts on a review only when it was asked to review it or made
/// the revision (to answer the comments on its own work). People are not
/// limited here; their other rules apply.
pub(crate) fn agent_may_act(
    conn: &Connection,
    actor: &Principal,
    found: &Found,
) -> Result<(), StoreError> {
    if actor.role != Role::Agent {
        return Ok(());
    }
    let allowed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM review_reviewer WHERE review_id = ?1 AND user_id = ?2)
             OR EXISTS (SELECT 1 FROM run r JOIN agent a ON a.id = r.agent_id
                        WHERE r.id = ?3 AND a.user_id = ?2)",
        params![found.id, actor.user_id, found.run_id],
        |row| row.get(0),
    )?;
    if allowed {
        return Ok(());
    }
    Err(Rejection::Forbidden(
        "you were not asked to review this change, so you cannot act on its review".into(),
    )
    .into())
}

/// The first message of a reviewer agent's run for the review `review_id`:
/// what it was asked, which tools to use and that it may act on this review
/// only. A review that no longer takes decisions is a conflict (no run).
pub fn reviewer_prompt(conn: &Connection, review_id: i64) -> Result<String, StoreError> {
    let (key, number, revision, current): (String, i64, String, bool) = conn
        .query_row(
            &format!(
                "SELECT p.key, i.number, v.revision, ({CURRENT_SQL})
                 FROM review r JOIN change c ON c.id = r.change_id
                 JOIN change_revision v ON v.id = r.revision_id
                 JOIN issue i ON i.id = c.issue_id JOIN project p ON p.id = i.project_id
                 WHERE r.id = ?1"
            ),
            [review_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .ok_or_else(|| not_found("review"))?;
    if !current {
        return Err(conflict(
            "the review is of an older revision or of a change no longer worked on",
        ));
    }
    Ok(format!(
        "You were asked to review revision {revision} of the change on {key}-{number} \
         (review {review_id}).\n\n\
         1. Read it with get_change_diff (issue {key}-{number}).\n\
         2. Comment with add_review_comment (review {review_id}): on a diff line where you can, \
         else a general comment.\n\
         3. Record your decision with decide_review (review {review_id}): approve, or \
         request_changes with a note saying what must change.\n\n\
         If you cannot check the result (it lies outside the change, or a person has to look \
         at it), do not decide: end with `NOT_FINISHED: why`.\n\n\
         Act only on review {review_id}. You were not asked to review any other change, and \
         the server refuses what you try on one."
    ))
}

/// Opens the review of a revision of the task's change: the newest one (a
/// `revision`, when named, must be it) of a change still being worked on. The
/// reviewers of the change's previous review are asked again. A revision
/// that has a review already answers that review and changes nothing.
pub fn open(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    revision: Option<&str>,
) -> Result<Review, StoreError> {
    may_write(actor)?;
    let (project_id, issue_id) = issue_of(tx, key, number)?;
    let change = crate::changes::for_issue(tx, key, number)?.ok_or_else(|| not_found("change"))?;
    if !change.state.is_active() {
        return Err(conflict(format!(
            "the change is {}; only a change still being worked on is reviewed",
            change.state.as_str()
        )));
    }
    let newest = change
        .revisions
        .last()
        .ok_or_else(|| invalid("the change has no revision to review"))?;
    if let Some(asked) = revision.map(str::trim)
        && asked != newest.revision
    {
        if change.revisions.iter().any(|r| r.revision == asked) {
            return Err(conflict(
                "only the newest revision of a change is reviewed; open the review of that one",
            ));
        }
        return Err(not_found("revision"));
    }
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM review WHERE revision_id = ?1",
            [newest.id],
            |row| row.get(0),
        )
        .optional()?;
    let id = match existing {
        Some(id) => id,
        None => insert_review(
            tx,
            now,
            Some(actor.user_id),
            project_id,
            issue_id,
            number,
            change.id,
            newest.id,
        )?,
    };
    read_review(tx, id)
}

/// Inserts the review of `revision_id` with the reviewers of the change's
/// previous review, and its event.
#[allow(clippy::too_many_arguments)]
fn insert_review(
    tx: &Transaction<'_>,
    now: i64,
    opened_by: Option<i64>,
    project_id: i64,
    issue_id: i64,
    number: i64,
    change_id: i64,
    revision_id: i64,
) -> Result<i64, StoreError> {
    let previous: Option<i64> = tx
        .query_row(
            "SELECT id FROM review WHERE change_id = ?1 ORDER BY id DESC LIMIT 1",
            [change_id],
            |row| row.get(0),
        )
        .optional()?;
    tx.execute(
        "INSERT INTO review (change_id, revision_id, state, opened_by, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![change_id, revision_id, ReviewState::Open, opened_by, now],
    )?;
    let id = tx.last_insert_rowid();
    if let Some(previous) = previous {
        tx.execute(
            "INSERT INTO review_reviewer (review_id, user_id, kind, requested_by, requested)
             SELECT ?1, user_id, kind, requested_by, ?2 FROM review_reviewer WHERE review_id = ?3",
            params![id, now, previous],
        )?;
    }
    let reviewers = reviewer_ids(tx, id)?;
    let revision: String = tx.query_row(
        "SELECT revision FROM change_revision WHERE id = ?1",
        [revision_id],
        |row| row.get(0),
    )?;
    emit_as(
        tx,
        now,
        opened_by,
        Some(project_id),
        "review",
        id,
        "review.opened",
        &json!({
            "issue_id": issue_id,
            "number": number,
            "change_id": change_id,
            "revision_id": revision_id,
            "revision": revision,
            "reviewers": reviewers,
            "automatic": opened_by.is_none(),
        }),
    )?;
    Ok(id)
}

fn reviewer_ids(conn: &Connection, review_id: i64) -> Result<Vec<i64>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT user_id FROM review_reviewer WHERE review_id = ?1 ORDER BY user_id")?;
    let rows = stmt.query_map([review_id], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The review of `revision_id` with `user_id`, an agent, asked for it. Asked
/// again when a run of an earlier request ended without the review deciding.
pub(crate) fn ensure_asked(
    tx: &Transaction<'_>,
    now: i64,
    change_id: i64,
    revision_id: i64,
    user_id: i64,
) -> Result<i64, StoreError> {
    let (project_id, issue_id, number): (i64, i64, i64) = tx.query_row(
        "SELECT c.project_id, c.issue_id, i.number
         FROM change c JOIN issue i ON i.id = c.issue_id WHERE c.id = ?1",
        [change_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM review WHERE revision_id = ?1",
            [revision_id],
            |row| row.get(0),
        )
        .optional()?;
    let id = match existing {
        Some(id) => id,
        None => insert_review(
            tx,
            now,
            None,
            project_id,
            issue_id,
            number,
            change_id,
            revision_id,
        )?,
    };
    let added = tx.execute(
        "INSERT OR IGNORE INTO review_reviewer (review_id, user_id, kind, requested_by, requested)
         VALUES (?1, ?2, ?3, NULL, ?4)",
        params![id, user_id, ActorKind::Agent, now],
    )?;
    let ran: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run r JOIN agent a ON a.id = r.agent_id
                        WHERE r.review_of = ?1 AND a.user_id = ?2
                          AND r.status NOT IN ('queued', 'starting', 'running'))",
        [id, user_id],
        |row| row.get(0),
    )?;
    if added == 1 || ran {
        emit_as(
            tx,
            now,
            None,
            Some(project_id),
            "review",
            id,
            "review.reviewer_requested",
            &json!({
                "issue_id": issue_id,
                "number": number,
                "change_id": change_id,
                "user_id": user_id,
                "kind": ActorKind::Agent,
            }),
        )?;
    }
    Ok(id)
}

/// Called by the end of a run that added `revision_id` to an existing
/// change, in the same transaction: when the change's newest review has
/// reviewers, the new revision gets its own review with them (and no
/// decisions). `None` when nothing was opened.
pub(crate) fn open_for_new_revision(
    tx: &Transaction<'_>,
    at: i64,
    change_id: i64,
    revision_id: i64,
) -> Result<Option<i64>, StoreError> {
    let asked: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM review_reviewer WHERE review_id =
             (SELECT id FROM review WHERE change_id = ?1 ORDER BY id DESC LIMIT 1))",
        [change_id],
        |row| row.get(0),
    )?;
    if !asked {
        return Ok(None);
    }
    let (project_id, issue_id, number): (i64, i64, i64) = tx.query_row(
        "SELECT c.project_id, c.issue_id, i.number
         FROM change c JOIN issue i ON i.id = c.issue_id WHERE c.id = ?1",
        [change_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    insert_review(
        tx,
        at,
        None,
        project_id,
        issue_id,
        number,
        change_id,
        revision_id,
    )
    .map(Some)
}

/// Called when a run reports its card finished: a newest revision that an
/// unfinished run left without its review gets it now.
pub(crate) fn open_when_finished(
    tx: &Transaction<'_>,
    at: i64,
    run_id: i64,
) -> Result<(), StoreError> {
    let newest: Option<(i64, i64)> = tx
        .query_row(
            "SELECT c.id, v.id FROM change c JOIN change_revision v ON v.change_id = c.id
             WHERE c.issue_id = (SELECT issue_id FROM run WHERE id = ?1)
               AND c.state IN ('open', 'published')
               AND v.id = (SELECT MAX(x.id) FROM change_revision x WHERE x.change_id = c.id)
               AND NOT EXISTS (SELECT 1 FROM review r WHERE r.revision_id = v.id)",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((change_id, revision_id)) = newest {
        open_for_new_revision(tx, at, change_id, revision_id)?;
    }
    Ok(())
}

/// Asks `user_id` (a person or an agent) to review. Only the review of the
/// newest revision takes reviewers; asking the same one again changes
/// nothing.
pub fn request_reviewer(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    review_id: i64,
    user_id: i64,
) -> Result<Review, StoreError> {
    may_write(actor)?;
    let found = find(tx, key, number, review_id)?;
    if !found.current {
        return Err(conflict(
            "this review is of an older revision or of a change no longer worked on; \
             ask for reviewers on the newest revision's review",
        ));
    }
    let Some((kind, disabled)) = kind_of(tx, user_id)? else {
        return Err(not_found("user"));
    };
    if disabled {
        return Err(invalid("that user is disabled and cannot review"));
    }
    let added = tx.execute(
        "INSERT OR IGNORE INTO review_reviewer (review_id, user_id, kind, requested_by, requested)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![found.id, user_id, kind, actor.user_id, now],
    )?;
    if added == 1 {
        tx.execute(
            "UPDATE review SET updated = ?1 WHERE id = ?2",
            params![now, found.id],
        )?;
        emit_as(
            tx,
            now,
            Some(actor.user_id),
            Some(found.project_id),
            "review",
            found.id,
            "review.reviewer_requested",
            &json!({
                "issue_id": found.issue_id,
                "number": found.number,
                "change_id": found.change_id,
                "user_id": user_id,
                "kind": kind,
            }),
        )?;
    }
    read_review(tx, found.id)
}

/// Why `actor` may not record `verdict` on the review `review_id` of a
/// revision made by `run_id`, if they may not. `None` for a review not
/// opened yet, which has no reviewers.
fn refusal(
    conn: &Connection,
    actor: &Principal,
    review_id: Option<i64>,
    run_id: i64,
    verdict: Verdict,
) -> Result<Option<String>, StoreError> {
    if verdict == Verdict::Approve
        && let Some(why) = crate::write_limit::refusal_for_run(conn, run_id)?
    {
        return Ok(Some(why));
    }
    let requested: bool = match review_id {
        Some(id) => conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM review_reviewer WHERE review_id = ?1 AND user_id = ?2)",
            params![id, actor.user_id],
            |row| row.get(0),
        )?,
        None => false,
    };
    match verdict {
        Verdict::Reject => {
            if !(actor.is_owner() || actor.role == Role::Member) {
                return Ok(Some(
                    "only the owner or a member with write access can reject a change".into(),
                ));
            }
        }
        Verdict::Approve | Verdict::RequestChanges => {
            if !(requested || actor.is_owner()) {
                return Ok(Some(
                    "only a requested reviewer or the owner can decide on this review".into(),
                ));
            }
        }
    }
    if verdict == Verdict::Approve {
        let (agent_user, started_by): (i64, Option<i64>) = conn.query_row(
            "SELECT a.user_id, r.created_by FROM run r JOIN agent a ON a.id = r.agent_id
             WHERE r.id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        // The owner may approve what they started: a single owner could
        // otherwise never approve their own agents' work.
        let started = started_by == Some(actor.user_id) && !actor.is_owner();
        if actor.user_id == agent_user || started {
            return Ok(Some(
                "this revision is your own work (you made or started its run), so you cannot \
                 approve it; ask another reviewer"
                    .into(),
            ));
        }
    }
    Ok(None)
}

/// The decisions `actor` may record now on the review of the newest revision
/// of the task's change, by the same rules [`decide`] applies; when that
/// revision has no review yet, as if it were opened with no reviewers.
/// Empty when there is nothing to decide on or they may not.
pub fn open_to(
    conn: &Connection,
    actor: &Principal,
    key: &str,
    number: i64,
) -> Result<Vec<Verdict>, StoreError> {
    if !actor.scope.allows_writes() {
        return Ok(Vec::new());
    }
    let Some(change) = crate::changes::for_issue(conn, key, number)? else {
        return Ok(Vec::new());
    };
    let Some(newest) = change.revisions.last() else {
        return Ok(Vec::new());
    };
    if !change.state.is_active() {
        return Ok(Vec::new());
    }
    let review: Option<(i64, ReviewState)> = conn
        .query_row(
            "SELECT id, state FROM review WHERE revision_id = ?1",
            [newest.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if review.is_some_and(|(_, state)| state == ReviewState::Rejected) {
        return Ok(Vec::new());
    }
    let mut open = Vec::new();
    for verdict in Verdict::ALL.iter().copied() {
        if refusal(
            conn,
            actor,
            review.map(|(id, _)| id),
            newest.run_id,
            verdict,
        )?
        .is_none()
        {
            open.push(verdict);
        }
    }
    Ok(open)
}

/// Why `actor` has no approval to give on the newest revision of the task's
/// change, and who has, in plain words. `None` when they may approve, and
/// when nobody could: a read-only key, no revision, a change no longer worked
/// on or a rejected revision.
pub fn why_no_approval(
    conn: &Connection,
    actor: &Principal,
    key: &str,
    number: i64,
) -> Result<Option<String>, StoreError> {
    if !actor.scope.allows_writes() {
        return Ok(None);
    }
    let Some(change) = crate::changes::for_issue(conn, key, number)? else {
        return Ok(None);
    };
    let Some(newest) = change.revisions.last() else {
        return Ok(None);
    };
    if !change.state.is_active() {
        return Ok(None);
    }
    let review: Option<(i64, ReviewState)> = conn
        .query_row(
            "SELECT id, state FROM review WHERE revision_id = ?1",
            [newest.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if review.is_some_and(|(_, state)| state == ReviewState::Rejected) {
        return Ok(None);
    }
    // Nobody may approve it, so naming who could would mislead.
    if let Some(why) = crate::write_limit::refusal_for_run(conn, newest.run_id)? {
        return Ok(Some(why));
    }
    let review_id = review.map(|(id, _)| id);
    if refusal(conn, actor, review_id, newest.run_id, Verdict::Approve)?.is_none() {
        return Ok(None);
    }
    let (maker, starter): (i64, Option<i64>) = conn.query_row(
        "SELECT a.user_id, r.created_by FROM run r JOIN agent a ON a.id = r.agent_id
         WHERE r.id = ?1",
        [newest.run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let why = if starter == Some(actor.user_id) {
        "you started the run that made this revision"
    } else if maker == actor.user_id {
        "your own run made this revision"
    } else {
        "you are not a requested reviewer of this revision"
    };
    let project = get_project(conn, key)?;
    let agents_count = agent_approvals_count(conn, project.id)?;
    let mut who = Vec::new();
    if let Some(id) = review_id {
        let mut stmt = conn.prepare(
            "SELECT u.name FROM review_reviewer v JOIN user u ON u.id = v.user_id
             WHERE v.review_id = ?1 AND u.disabled = 0 AND u.role <> 'owner'
               AND u.id <> ?2 AND u.id IS NOT ?3 AND (v.kind = 'person' OR ?4)
             ORDER BY u.name",
        )?;
        let names = stmt.query_map(params![id, maker, starter, agents_count], |row| {
            row.get::<_, String>(0)
        })?;
        for name in names {
            who.push(name?);
        }
    }
    let owner_may: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM user WHERE role = 'owner' AND disabled = 0
                        AND id <> ?1)",
        [maker],
        |row| row.get(0),
    )?;
    if owner_may {
        who.push("the owner".to_string());
    }
    let who = if who.is_empty() {
        "Nobody can approve it yet: someone who did not make or start that run has to be \
         asked to review it."
            .to_string()
    } else {
        format!("Who can approve: {}.", who.join(", "))
    };
    Ok(Some(format!("You cannot approve: {why}. {who}")))
}

/// Each actor's newest decision on the review, counted:
/// `(rejects, change requests, person approvals, agent approvals)`.
fn tally(conn: &Connection, review_id: i64) -> Result<(i64, i64, i64, i64), StoreError> {
    Ok(conn.query_row(
        "SELECT
             COUNT(*) FILTER (WHERE d.decision = 'reject'),
             COUNT(*) FILTER (WHERE d.decision = 'request_changes'),
             COUNT(*) FILTER (WHERE d.decision = 'approve' AND d.actor_kind = 'person'),
             COUNT(*) FILTER (WHERE d.decision = 'approve' AND d.actor_kind = 'agent')
         FROM review_decision d
         WHERE d.review_id = ?1 AND d.id = (SELECT MAX(id) FROM review_decision
                                            WHERE review_id = d.review_id AND actor_id = d.actor_id)",
        [review_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?)
}

/// Whether the project counts an agent's approval as an approval.
pub fn agent_approvals_count(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    let on: Option<bool> = conn
        .query_row(
            "SELECT agent_approvals_count <> 0 FROM project WHERE id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?;
    on.ok_or_else(|| not_found("project"))
}

/// Turns the project's "agent approvals count" setting on or off; the owner
/// only. One `project.updated` event `{agent_approvals_count}` when it
/// changed; `false` and nothing written when it was so already. Reviews keep
/// their stored state: only [`revision_approved`] reads the setting.
pub fn set_agent_approvals_count(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    on: bool,
) -> Result<bool, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden(
            "only the owner can change whether an agent's approval counts".to_string(),
        )
        .into());
    }
    let project = get_project(tx, key)?;
    if agent_approvals_count(tx, project.id)? == on {
        return Ok(false);
    }
    tx.execute(
        "UPDATE project SET agent_approvals_count = ?1 WHERE id = ?2",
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
        &json!({ "agent_approvals_count": on }),
    )?;
    Ok(true)
}

/// Whether the revision `revision_id` (a change revision's row id) is
/// approved: its review has no rejection and no request for changes standing,
/// and a person's approval, an agent's while the project's "agent approvals
/// count" is on, or that of the reviewer Aurora chose for the card
/// ([`crate::card_review`]). `false` for a revision with no review.
pub fn revision_approved(conn: &Connection, revision_id: i64) -> Result<bool, StoreError> {
    let found: Option<(i64, i64)> = conn
        .query_row(
            "SELECT r.id, c.project_id FROM review r JOIN change c ON c.id = r.change_id
             WHERE r.revision_id = ?1",
            [revision_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((review_id, project_id)) = found else {
        return Ok(false);
    };
    let (rejects, changes, people, agents) = tally(conn, review_id)?;
    if rejects > 0 || changes > 0 {
        return Ok(false);
    }
    Ok(people > 0
        || (agents > 0
            && (agent_approvals_count(conn, project_id)?
                || crate::card_review::approved(conn, review_id)?)))
}

/// The state the decisions give: each actor's newest decision counts.
fn settle(conn: &Connection, review_id: i64) -> Result<ReviewState, StoreError> {
    let (rejects, changes, person_approvals, _) = tally(conn, review_id)?;
    Ok(if rejects > 0 {
        ReviewState::Rejected
    } else if changes > 0 {
        ReviewState::ChangesRequested
    } else if person_approvals > 0 {
        ReviewState::Approved
    } else {
        ReviewState::Open
    })
}

fn clean_note(note: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(invalid(format!(
            "a decision's note is at most {MAX_NOTE_CHARS} characters"
        )));
    }
    Ok(Some(note.to_string()))
}

/// Records `actor`'s decision on the review, with the review's new state
/// and the event, in the caller's transaction. Returns the review and the
/// new decision's id. The decision is stored with the actor's own kind.
#[allow(clippy::too_many_arguments)]
pub fn decide(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    review_id: i64,
    verdict: Verdict,
    note: Option<&str>,
) -> Result<(Review, i64), StoreError> {
    may_write(actor)?;
    let note = clean_note(note)?;
    let found = find(tx, key, number, review_id)?;
    if found.state == ReviewState::Rejected {
        return Err(conflict(
            "this review was rejected; a new revision starts a new review",
        ));
    }
    if !found.current {
        return Err(conflict(
            "this review is of an older revision or of a change no longer worked on; \
             decide on the newest revision's review",
        ));
    }
    agent_may_act(tx, actor, &found)?;
    if let Some(reason) = refusal(tx, actor, Some(found.id), found.run_id, verdict)? {
        return Err(Rejection::Forbidden(reason).into());
    }
    let Some((kind, _)) = kind_of(tx, actor.user_id)? else {
        return Err(not_found("user"));
    };
    tx.execute(
        "INSERT INTO review_decision (review_id, actor_id, actor_kind, decision, note, created)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![found.id, actor.user_id, kind, verdict, note, now],
    )?;
    let decision_id = tx.last_insert_rowid();
    let to = settle(tx, found.id)?;
    tx.execute(
        "UPDATE review SET state = ?1, updated = ?2 WHERE id = ?3",
        params![to, now, found.id],
    )?;
    failpoints::hit(Point::ReviewMidDecision);
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(found.project_id),
        "review",
        found.id,
        "review.decision_recorded",
        &json!({
            "issue_id": found.issue_id,
            "number": found.number,
            "change_id": found.change_id,
            "revision_id": found.revision_id,
            "revision": found.revision,
            "decision_id": decision_id,
            "actor_id": actor.user_id,
            "actor_kind": kind,
            "decision": verdict,
            "from": found.state,
            "to": to,
        }),
    )?;
    crate::card_review::decided(
        tx,
        now,
        actor,
        found.issue_id,
        found.id,
        verdict,
        note.as_deref(),
    )?;
    Ok((read_review(tx, found.id)?, decision_id))
}

fn reviewer_row(row: &Row<'_>) -> rusqlite::Result<Reviewer> {
    Ok(Reviewer {
        user_id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        requested_by: row.get(3)?,
        requested: row.get(4)?,
    })
}

fn decision_row(row: &Row<'_>) -> rusqlite::Result<Decision> {
    Ok(Decision {
        id: row.get(0)?,
        actor_id: row.get(1)?,
        actor_name: row.get(2)?,
        actor_kind: row.get(3)?,
        decision: row.get(4)?,
        note: row.get(5)?,
        created: row.get(6)?,
    })
}

fn read_review(conn: &Connection, id: i64) -> Result<Review, StoreError> {
    let mut review = conn.query_row(
        &format!(
            "SELECT r.id, r.change_id, r.revision_id, v.revision, r.state, r.opened_by,
                    r.created, r.updated, ({CURRENT_SQL})
             FROM review r JOIN change c ON c.id = r.change_id
             JOIN change_revision v ON v.id = r.revision_id WHERE r.id = ?1"
        ),
        [id],
        |row| {
            Ok(Review {
                id: row.get(0)?,
                change_id: row.get(1)?,
                revision_id: row.get(2)?,
                revision: row.get(3)?,
                state: row.get(4)?,
                opened_by: row.get(5)?,
                created: row.get(6)?,
                updated: row.get(7)?,
                current: row.get(8)?,
                person_approvals: 0,
                agent_approvals: 0,
                reviewers: Vec::new(),
                decisions: Vec::new(),
            })
        },
    )?;
    let mut stmt = conn.prepare(
        "SELECT rr.user_id, u.name, rr.kind, rr.requested_by, rr.requested
         FROM review_reviewer rr JOIN user u ON u.id = rr.user_id
         WHERE rr.review_id = ?1 ORDER BY rr.requested, rr.user_id",
    )?;
    review.reviewers = stmt
        .query_map([id], reviewer_row)?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare(
        "SELECT d.id, d.actor_id, u.name, d.actor_kind, d.decision, d.note, d.created
         FROM review_decision d JOIN user u ON u.id = d.actor_id
         WHERE d.review_id = ?1 ORDER BY d.id",
    )?;
    review.decisions = stmt
        .query_map([id], decision_row)?
        .collect::<Result<_, _>>()?;
    for (i, d) in review.decisions.iter().enumerate() {
        let newest_of_actor = !review.decisions[i + 1..]
            .iter()
            .any(|later| later.actor_id == d.actor_id);
        if newest_of_actor && d.decision == Verdict::Approve {
            match d.actor_kind {
                ActorKind::Person => review.person_approvals += 1,
                ActorKind::Agent => review.agent_approvals += 1,
            }
        }
    }
    Ok(review)
}

/// The reviews of the task's change (the one [`crate::changes::for_issue`]
/// answers), oldest first; empty when the task has no change.
pub fn for_issue(conn: &Connection, key: &str, number: i64) -> Result<Vec<Review>, StoreError> {
    let Some(change) = crate::changes::for_issue(conn, key, number)? else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare("SELECT id FROM review WHERE change_id = ?1 ORDER BY id")?;
    let ids: Vec<i64> = stmt
        .query_map([change.id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    ids.into_iter().map(|id| read_review(conn, id)).collect()
}

/// One review of a change of the task.
pub fn get(
    conn: &Connection,
    key: &str,
    number: i64,
    review_id: i64,
) -> Result<Review, StoreError> {
    let found = find(conn, key, number, review_id)?;
    read_review(conn, found.id)
}
