//! The held states: a card in an `idea` column, and everything under it, is
//! only talked about and planned; in a `proposal` column its planned tasks wait
//! for approval. Nothing there is started or built, and only a person moves a
//! card on from them.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::gates::{Block, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::projects::{self, Rejection, StateType, conflict};

struct Holder {
    id: i64,
    identifier: String,
    state: StateType,
}

/// The nearest held card among `issue_id` and the cards above it.
fn holder(conn: &Connection, issue_id: i64) -> Result<Option<Holder>, StoreError> {
    Ok(conn
        .query_row(
            "WITH RECURSIVE up (id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT i.parent_id, up.depth + 1 FROM up JOIN issue i ON i.id = up.id
                 WHERE i.parent_id IS NOT NULL AND up.depth < 64
             )
             SELECT i.id, p.key || '-' || i.number, c.state_type FROM up
             JOIN issue i ON i.id = up.id
             JOIN \"column\" c ON c.id = i.column_id
             JOIN project p ON p.id = i.project_id
             WHERE c.state_type IN (?2, ?3) ORDER BY up.depth LIMIT 1",
            params![issue_id, StateType::Idea, StateType::Proposal],
            |row| {
                Ok(Holder {
                    id: row.get(0)?,
                    identifier: row.get(1)?,
                    state: row.get(2)?,
                })
            },
        )
        .optional()?)
}

fn words(held: &Holder) -> String {
    let card = &held.identifier;
    if held.state == StateType::Proposal {
        format!(
            "{card} is a proposal that waits for approval: nothing on or under it is started \
             or built until a person approves it"
        )
    } else {
        format!(
            "{card} is still an idea: nothing on or under it is started or built until a \
             person moves it out of the idea state"
        )
    }
}

/// Why nothing may be started or built on the card, if so.
pub(crate) fn refusal(conn: &Connection, issue_id: i64) -> Result<Option<String>, StoreError> {
    Ok(holder(conn, issue_id)?.map(|held| words(&held)))
}

/// A planner made a task under `parent`: the idea it belongs to now waits for
/// approval. Aurora moves the card itself; no gate on moves is asked.
pub(crate) fn planned(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    parent: i64,
) -> Result<(), StoreError> {
    let Some(idea) = holder(tx, parent)?.filter(|held| held.state == StateType::Idea) else {
        return Ok(());
    };
    let (project_id, from_column): (i64, i64) = tx.query_row(
        "SELECT project_id, column_id FROM issue WHERE id = ?1",
        [idea.id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let to_column = crate::plans::proposal_column(tx, now, actor, project)?;
    let (from, to) = crate::issues::place_at_end(tx, now, idea.id, to_column)?;
    projects::emit(
        tx,
        now,
        actor,
        project_id,
        "issue",
        idea.id,
        "issue.moved",
        &json!({
            "from": { "column_id": from_column, "position": from },
            "to": { "column_id": to_column, "position": to },
        }),
    )
}

fn state_of(conn: &Connection, column_id: i64) -> Result<StateType, StoreError> {
    Ok(conn.query_row(
        "SELECT state_type FROM \"column\" WHERE id = ?1",
        [column_id],
        |row| row.get(0),
    )?)
}

fn under_way(state: StateType) -> bool {
    matches!(state, StateType::Started | StateType::Completed)
}

fn person_only() -> StoreError {
    Rejection::Forbidden("only a person can move a card out of the idea or proposal state".into())
        .into()
}

/// A card may not become held while it, or a card under it, is being worked on
/// or planned into a cycle. `moved` is the card's own new column when the card
/// itself goes to a held state.
fn check_becoming_held(
    conn: &Connection,
    issue_id: i64,
    moved_to_idea: bool,
) -> Result<(), StoreError> {
    match busy(conn, issue_id, moved_to_idea)? {
        Some(busy) => Err(conflict(format!(
            "this cannot go to the idea state: {busy}"
        ))),
        None => Ok(()),
    }
}

/// What on the card or under it is being worked on or planned into a cycle.
pub(crate) fn busy(
    conn: &Connection,
    issue_id: i64,
    moved_to_idea: bool,
) -> Result<Option<String>, StoreError> {
    let busy = conn
        .query_row(
            "WITH RECURSIVE down (id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT i.id, down.depth + 1 FROM down JOIN issue i ON i.parent_id = down.id
                 WHERE down.depth < 64
             )
             SELECT p.key || '-' || i.number || CASE
                      WHEN EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id
                                   AND r.status IN ('starting', 'running')
                                   AND r.question_id IS NULL) THEN ' has a run at work'
                      WHEN EXISTS (SELECT 1 FROM cycle_card m JOIN cycle y ON y.id = m.cycle_id
                                   WHERE m.issue_id = i.id AND y.state <> 'closed')
                          THEN ' is in a cycle'
                      ELSE ' is in progress'
                    END
             FROM down
             JOIN issue i ON i.id = down.id
             JOIN \"column\" c ON c.id = i.column_id
             JOIN project p ON p.id = i.project_id
             WHERE EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id
                           AND r.status IN ('starting', 'running') AND r.question_id IS NULL)
                OR EXISTS (SELECT 1 FROM cycle_card m JOIN cycle y ON y.id = m.cycle_id
                           WHERE m.issue_id = i.id AND y.state <> 'closed')
                OR (c.state_type = ?2 AND NOT (i.id = ?1 AND ?3))
             ORDER BY down.depth, i.number LIMIT 1",
            params![issue_id, StateType::Started, moved_to_idea],
            |row| row.get(0),
        )
        .optional()?;
    Ok(busy)
}

/// Asked before a card changes column.
pub(crate) fn check_move(
    conn: &Connection,
    actor: &Principal,
    issue_id: i64,
    from_column: i64,
    to_column: i64,
) -> Result<(), StoreError> {
    if from_column == to_column {
        return Ok(());
    }
    let (from, to) = (state_of(conn, from_column)?, state_of(conn, to_column)?);
    if from.is_held() && !to.is_held() && actor.role == Role::Agent {
        return Err(person_only());
    }
    if to.is_held() && !from.is_held() {
        check_becoming_held(conn, issue_id, true)?;
    }
    if under_way(to) {
        // The card's own idea state ends with this move; the cards above stay.
        let parent: Option<i64> = conn.query_row(
            "SELECT parent_id FROM issue WHERE id = ?1",
            [issue_id],
            |row| row.get(0),
        )?;
        if let Some(parent) = parent
            && let Some(why) = refusal(conn, parent)?
        {
            return Err(conflict(why));
        }
    }
    Ok(())
}

/// Asked before a card is created under `parent` in `column_id`.
pub(crate) fn check_create(
    conn: &Connection,
    parent: Option<i64>,
    column_id: i64,
) -> Result<(), StoreError> {
    if let Some(parent) = parent
        && under_way(state_of(conn, column_id)?)
        && let Some(why) = refusal(conn, parent)?
    {
        return Err(conflict(why));
    }
    Ok(())
}

/// Asked before a card gets another parent: taking it out from under an idea is
/// a move out of the idea state, and putting it under one holds it.
pub(crate) fn check_reparent(
    conn: &Connection,
    actor: &Principal,
    issue_id: i64,
    old_parent: Option<i64>,
    new_parent: Option<i64>,
    column_id: i64,
) -> Result<(), StoreError> {
    // A held card itself stays held wherever it hangs.
    if state_of(conn, column_id)?.is_held() {
        return Ok(());
    }
    if actor.role == Role::Agent
        && let Some(parent) = new_parent
        && crate::plan_approval::holds_new(conn, actor, parent)?
    {
        let under = |card: Option<i64>| match card {
            Some(id) => crate::plan_approval::approved_above(conn, id),
            None => Ok(None),
        };
        if under(old_parent)? != under(new_parent)? {
            return Err(Rejection::Forbidden(
                "only a person can move a card into an approved plan".into(),
            )
            .into());
        }
    }
    let held = |parent: Option<i64>| match parent {
        Some(id) => holder(conn, id).map(|card| card.is_some()),
        None => Ok(false),
    };
    match (held(old_parent)?, held(new_parent)?) {
        (true, false) if actor.role == Role::Agent => Err(person_only()),
        (false, true) => check_becoming_held(conn, issue_id, false),
        _ => Ok(()),
    }
}

/// A change made earlier is not joined while its card is held.
pub struct IdeaHold;

impl Gate for IdeaHold {
    fn name(&self) -> &'static str {
        "idea_state"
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
        let Subject::Change { change_id, .. } = *subject else {
            return Ok(Verdict::Allow);
        };
        let issue: Option<i64> = conn
            .query_row(
                "SELECT issue_id FROM change WHERE id = ?1",
                [change_id],
                |row| row.get(0),
            )
            .optional()?;
        let why = match issue {
            Some(id) => refusal(conn, id)?,
            None => None,
        };
        Ok(match why {
            Some(reason) => Verdict::Block(Block {
                reason,
                owner: Owner::Workflow,
                lasting: Lasting::Permanent,
                lift: Lift::Nobody,
            }),
            None => Verdict::Allow,
        })
    }
}
