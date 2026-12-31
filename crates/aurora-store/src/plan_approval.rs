//! A person's approval of a card's plan. It covers the plan as it was shown:
//! [`Pending::fingerprint`] names that state, and [`approve`] refuses any
//! other. A team only asks ([`request`]).

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::card_chats::{self, planning};
use crate::issues::{self, MoveTarget};
use crate::projects::{self, Rejection, StateType, conflict, emit, invalid, not_found};
use crate::{cycle_tree, idea_state, workflow_engine};

#[derive(Debug, Clone, Serialize)]
pub struct PendingTask {
    pub number: i64,
    pub title: String,
    /// 1 for a direct subtask.
    pub depth: usize,
    pub team: Option<String>,
    pub description: Option<String>,
    /// The tasks that block it.
    pub waits_for: Vec<i64>,
}

/// A plan that waits for a person.
#[derive(Debug, Clone, Serialize)]
pub struct Pending {
    pub fingerprint: String,
    /// The whole plan, depth first.
    pub tasks: Vec<PendingTask>,
    /// The card itself is still an idea or a proposal. Otherwise only tasks
    /// added after its approval wait.
    pub whole: bool,
}

struct Row {
    id: i64,
    parent: i64,
    state: StateType,
    assignee: Option<i64>,
    task: PendingTask,
}

/// The cards under `top`, depth first by number, without archived and canceled
/// ones and what hangs under them.
fn rows(conn: &Connection, top: i64) -> Result<Vec<Row>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE down (id, depth, path) AS (
             SELECT ?1, 0, ''
             UNION ALL
             SELECT i.id, down.depth + 1, down.path || printf('/%012d', i.number)
             FROM down JOIN issue i ON i.parent_id = down.id
             JOIN \"column\" c ON c.id = i.column_id
             WHERE down.depth < 64 AND i.archived = 0 AND c.state_type <> ?2
         )
         SELECT i.id, i.parent_id, c.state_type, i.assignee_id, i.number, i.title, down.depth,
                u.name, i.description
         FROM down JOIN issue i ON i.id = down.id JOIN \"column\" c ON c.id = i.column_id
         LEFT JOIN user u ON u.id = i.assignee_id
         WHERE down.depth > 0 ORDER BY down.path",
    )?;
    let rows = stmt
        .query_map(params![top, StateType::Canceled], |row| {
            Ok(Row {
                id: row.get(0)?,
                parent: row.get(1)?,
                state: row.get(2)?,
                assignee: row.get(3)?,
                task: PendingTask {
                    number: row.get(4)?,
                    title: row.get(5)?,
                    depth: usize::from(row.get::<_, u16>(6)?),
                    team: row.get(7)?,
                    description: row.get(8)?,
                    waits_for: Vec::new(),
                },
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The links with an end on one of the cards, as `(from, to, kind)`.
fn links(conn: &Connection, rows: &[Row]) -> Result<Vec<(i64, i64, String)>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT from_issue_id, to_issue_id, kind FROM issue_link
         WHERE from_issue_id = ?1 OR to_issue_id = ?1",
    )?;
    let mut links = Vec::new();
    for row in rows {
        let found = stmt
            .query_map([row.id], |link| {
                Ok((link.get(0)?, link.get(1)?, link.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        links.extend(found);
    }
    links.sort();
    links.dedup();
    Ok(links)
}

fn state_of(conn: &Connection, issue_id: i64) -> Result<StateType, StoreError> {
    Ok(conn.query_row(
        "SELECT c.state_type FROM issue i JOIN \"column\" c ON c.id = i.column_id
         WHERE i.id = ?1",
        [issue_id],
        |row| row.get(0),
    )?)
}

/// What of the plan under the card waits for approval: all of it while the
/// card is held, else the tasks in a proposal column.
pub fn pending(conn: &Connection, top: i64) -> Result<Option<Pending>, StoreError> {
    let mut rows = rows(conn, top)?;
    let whole = state_of(conn, top)?.is_held();
    let waits = if whole {
        !rows.is_empty()
    } else {
        rows.iter().any(|row| row.state == StateType::Proposal)
    };
    if !waits {
        return Ok(None);
    }
    let links = links(conn, &rows)?;
    let plan: Vec<_> = rows
        .iter()
        .map(|row| {
            let task = &row.task;
            (
                row.id,
                row.parent,
                &task.title,
                &task.description,
                row.assignee,
            )
        })
        .collect();
    let text = serde_json::to_vec(&(plan, &links))?;
    let fingerprint = format!("{:x}", Sha256::digest(text));
    let numbers: Vec<(i64, i64)> = rows.iter().map(|r| (r.id, r.task.number)).collect();
    for row in &mut rows {
        row.task.waits_for = links
            .iter()
            .filter(|(_, to, kind)| *to == row.id && kind == "blocks")
            .filter_map(|(from, _, _)| numbers.iter().find(|(id, _)| id == from))
            .map(|(_, number)| *number)
            .collect();
    }
    Ok(Some(Pending {
        fingerprint,
        tasks: rows.into_iter().map(|row| row.task).collect(),
        whole,
    }))
}

fn find(conn: &Connection, project: &str, number: i64) -> Result<(i64, i64), StoreError> {
    conn.query_row(
        "SELECT i.id, p.id FROM issue i JOIN project p ON p.id = i.project_id
         WHERE p.key = ?1 AND i.number = ?2",
        params![project, number],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| not_found("issue"))
}

/// [`pending`], by the card's key.
pub fn pending_of(
    conn: &Connection,
    project: &str,
    number: i64,
) -> Result<Option<Pending>, StoreError> {
    pending(conn, find(conn, project, number)?.0)
}

/// The plan a chat shows with its approve button: its team asked, and
/// something still waits.
pub(crate) fn asked_in(conn: &Connection, chat_id: i64) -> Result<Option<Pending>, StoreError> {
    let issue: Option<i64> = conn
        .query_row(
            "SELECT ch.issue_id FROM plan_request r JOIN card_chat ch ON ch.id = r.chat_id
             WHERE r.chat_id = ?1",
            [chat_id],
            |row| row.get(0),
        )
        .optional()?;
    match issue {
        Some(issue) => pending(conn, issue),
        None => Ok(None),
    }
}

/// The planner of the run asks the person of its chat to approve the plan.
/// It approves nothing. `project` and `number` name the chat's card.
pub fn request(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    project: &str,
    number: i64,
) -> Result<(), StoreError> {
    let (Some(planning), Some((chat_id, _))) = (
        planning::of_run(tx, run_id)?,
        card_chats::of_run(tx, run_id)?,
    ) else {
        return Err(Rejection::Forbidden(
            "only the run of a planning chat asks for approval".into(),
        )
        .into());
    };
    let (issue_id, project_id): (i64, i64) = tx.query_row(
        "SELECT i.id, i.project_id FROM card_chat ch JOIN issue i ON i.id = ch.issue_id
         WHERE ch.id = ?1",
        [chat_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if find(tx, project, number)?.0 != issue_id {
        return Err(invalid("ask for approval of the card this chat is about"));
    }
    if pending(tx, issue_id)?.is_none() {
        return Err(invalid(
            "nothing waits for approval: add the subtasks under this card first",
        ));
    }
    tx.execute(
        "INSERT INTO plan_request (chat_id, created) VALUES (?1, ?2)
         ON CONFLICT (chat_id) DO UPDATE SET created = ?2",
        [chat_id, now],
    )?;
    emit(
        tx,
        now,
        &planning.actor(),
        project_id,
        "issue",
        issue_id,
        "chat.approval_asked",
        &json!({ "chat_id": chat_id }),
    )
}

fn forget_requests(tx: &Transaction<'_>, issue_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM plan_request
         WHERE chat_id IN (SELECT id FROM card_chat WHERE issue_id = ?1)",
        [issue_id],
    )?;
    Ok(())
}

/// A person approves the plan that `shown` names: the card leaves the idea or
/// proposal state, and so does every proposed task under it.
pub fn approve(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    number: i64,
    shown: &str,
) -> Result<(), StoreError> {
    if actor.role == Role::Agent
        || actor.scope != Scope::Write
        || !workflow_engine::is_person(tx, actor.user_id)?
    {
        return Err(Rejection::Forbidden("only a person can approve a plan".into()).into());
    }
    let (issue_id, project_id) = find(tx, project, number)?;
    let Some(plan) = pending(tx, issue_id)? else {
        return Err(conflict("nothing on this card waits for approval"));
    };
    if plan.fingerprint != shown {
        return Err(conflict(
            "the plan changed since it was shown, so nothing was approved; here it is as it is now",
        ));
    }
    let columns = projects::list_columns(tx, project)?;
    let column_id = [StateType::Backlog, StateType::Unstarted]
        .into_iter()
        .find_map(|state| columns.iter().find(|c| c.state_type == state))
        .ok_or_else(|| invalid("add a backlog column in the project's settings"))?
        .id;
    let move_to = |number: i64| {
        let target = MoveTarget {
            column_id,
            ..MoveTarget::default()
        };
        issues::move_issue(tx, now, actor, project, number, target)
    };
    if plan.whole {
        move_to(number)?;
    }
    // Parents come first, so a task is free when those under it move.
    for row in rows(tx, issue_id)? {
        if row.state == StateType::Proposal {
            move_to(row.task.number)?;
            cycle_tree::join(tx, now, actor, project_id, row.id)?;
        }
    }
    forget_requests(tx, issue_id)
}

/// Told of every change of column: a person taking a card out of the idea or
/// proposal state approves its plan, and a card that goes back loses that.
pub(crate) fn moved(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    issue_id: i64,
    from_column: i64,
    to_column: i64,
) -> Result<(), StoreError> {
    let state = |column: i64| -> Result<StateType, StoreError> {
        Ok(tx.query_row(
            "SELECT state_type FROM \"column\" WHERE id = ?1",
            [column],
            |row| row.get(0),
        )?)
    };
    let (from, to) = (state(from_column)?, state(to_column)?);
    if from.is_held() && !to.is_held() && to != StateType::Canceled && actor.role != Role::Agent {
        tx.execute(
            "INSERT INTO plan_approval (issue_id, person_id, created) VALUES (?1, ?2, ?3)
             ON CONFLICT (issue_id) DO UPDATE SET person_id = ?2, created = ?3",
            params![issue_id, actor.user_id, now],
        )?;
        forget_requests(tx, issue_id)?;
    } else if to.is_held() && !from.is_held() {
        tx.execute("DELETE FROM plan_approval WHERE issue_id = ?1", [issue_id])?;
    }
    Ok(())
}

/// The nearest card with an approved plan among `issue_id` and those above it.
pub(crate) fn approved_above(conn: &Connection, issue_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "WITH RECURSIVE up (id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT i.parent_id, up.depth + 1 FROM up JOIN issue i ON i.id = up.id
                 WHERE i.parent_id IS NOT NULL AND up.depth < 64
             )
             SELECT up.id FROM up JOIN plan_approval a ON a.issue_id = up.id
             ORDER BY up.depth LIMIT 1",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Whether a card `actor` creates under `parent` must wait for a new approval.
/// Under a held card it waits anyway.
pub(crate) fn holds_new(
    conn: &Connection,
    actor: &Principal,
    parent: i64,
) -> Result<bool, StoreError> {
    Ok(actor.role == Role::Agent
        && idea_state::refusal(conn, parent)?.is_none()
        && approved_above(conn, parent)?.is_some())
}
