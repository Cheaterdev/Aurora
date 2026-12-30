//! A cycle holds trees. Putting a card in a cycle brings every unfinished
//! subtask under it, a subtask added later joins its parent's cycle, and what a
//! closed cycle did not finish carries over to the next one.
//!
//! Each card keeps its own membership row, so everything that asks whether a
//! card is in a cycle needs to know nothing about trees.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::projects::{StateType, emit};

/// The subtasks under the card, at any depth, that are still to be built. A
/// canceled, archived or idea card is left out with all that is under it.
pub(crate) fn unfinished_below(conn: &Connection, card: i64) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "WITH RECURSIVE down (id, depth) AS (
             SELECT ?1, 0
             UNION ALL
             SELECT i.id, down.depth + 1 FROM down
             JOIN issue i ON i.parent_id = down.id
             JOIN \"column\" c ON c.id = i.column_id
             WHERE down.depth < 64 AND i.archived = 0 AND c.state_type NOT IN (?2, ?3, ?5)
         )
         SELECT i.id FROM down
         JOIN issue i ON i.id = down.id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE down.depth > 0 AND c.state_type <> ?4
         ORDER BY down.depth, i.number",
    )?;
    let ids = stmt
        .query_map(
            params![
                card,
                StateType::Canceled,
                StateType::Idea,
                StateType::Completed,
                StateType::Proposal
            ],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// The cycle, not closed, that holds the card.
pub(crate) fn current(conn: &Connection, card: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT m.cycle_id FROM cycle_card m JOIN cycle y ON y.id = m.cycle_id
             WHERE m.issue_id = ?1 AND y.state <> 'closed'",
            [card],
            |row| row.get(0),
        )
        .optional()?)
}

/// Changes the card's membership from `from` (its cycle that is not closed) to
/// `to`, with the event of the change.
pub(crate) fn place(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    card: i64,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<(), StoreError> {
    if let Some(from) = from {
        tx.execute(
            "DELETE FROM cycle_card WHERE cycle_id = ?1 AND issue_id = ?2",
            [from, card],
        )?;
    }
    if let Some(to) = to {
        tx.execute(
            "INSERT INTO cycle_card (cycle_id, issue_id, added) VALUES (?1, ?2, ?3)",
            params![to, card, now],
        )?;
    }
    tx.execute("UPDATE issue SET updated = ?1 WHERE id = ?2", [now, card])?;
    // An update of the card, so its history, the live pages and every consumer
    // of card changes see it.
    emit(
        tx,
        now,
        actor,
        project_id,
        "issue",
        card,
        "issue.updated",
        &json!({ "changes": { "cycle": { "from": from, "to": to } } }),
    )?;
    Ok(())
}

struct Node {
    parent: Option<i64>,
    state: StateType,
    archived: bool,
}

fn node(conn: &Connection, id: i64) -> Result<Node, StoreError> {
    Ok(conn.query_row(
        "SELECT i.parent_id, c.state_type, i.archived FROM issue i
         JOIN \"column\" c ON c.id = i.column_id WHERE i.id = ?1",
        [id],
        |row| {
            Ok(Node {
                parent: row.get(0)?,
                state: row.get(1)?,
                archived: row.get(2)?,
            })
        },
    )?)
}

/// Brings a card that just became unfinished work under another (created,
/// moved under it or reopened) into that card's cycle, with all under it.
///
/// Call it before the cards above follow their subtasks: completed cards
/// between it and the cycle's card are about to reopen, and join too.
pub(crate) fn join(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    card: i64,
) -> Result<(), StoreError> {
    let own = node(tx, card)?;
    if own.archived
        || matches!(own.state, StateType::Completed | StateType::Canceled)
        || current(tx, card)?.is_some()
        || crate::idea_state::refusal(tx, card)?.is_some()
    {
        return Ok(());
    }
    let mut joining = vec![card];
    let mut above = own.parent;
    let cycle = loop {
        let Some(id) = above else {
            return Ok(());
        };
        if let Some(cycle) = current(tx, id)? {
            break cycle;
        }
        // An unfinished card outside every cycle was left out on purpose.
        let parent = node(tx, id)?;
        if parent.state != StateType::Completed {
            return Ok(());
        }
        joining.push(id);
        above = parent.parent;
    };
    joining.extend(unfinished_below(tx, card)?);
    for id in joining {
        if current(tx, id)?.is_none() {
            place(tx, now, actor, project_id, id, None, Some(cycle))?;
        }
    }
    Ok(())
}

/// Puts what the closed cycle `from` did not finish into the cycle `to`. The
/// closed cycle keeps its cards.
pub(crate) fn carry(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    from: i64,
    to: i64,
) -> Result<(), StoreError> {
    let cards = tx
        .prepare(
            "SELECT i.id FROM cycle_card m JOIN issue i ON i.id = m.issue_id
             JOIN \"column\" c ON c.id = i.column_id
             WHERE m.cycle_id = ?1 AND i.archived = 0 AND c.state_type NOT IN (?2, ?3)
             ORDER BY i.number",
        )?
        .query_map(
            params![from, StateType::Completed, StateType::Canceled],
            |row| row.get::<_, i64>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    for card in cards {
        if current(tx, card)?.is_none() && crate::idea_state::refusal(tx, card)?.is_none() {
            place(tx, now, actor, project_id, card, None, Some(to))?;
        }
    }
    Ok(())
}
