//! A workflow pauses itself while people are busy: after a burst of their
//! changes to the board, when one edits its plan document, or when one closes,
//! cancels or reassigns a card with a run of it queued or going. The engine
//! calls [`check`] for every event, before the event is matched, in the same
//! transaction as its cursor move. Only an agent's pause is paused again.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::StoreError;
use crate::events::Event;
use crate::projects::{emit_as, is_imported};
use crate::workflows::Workflow;

/// The event kinds that count as a change of the board.
const BOARD: [&str; 5] = [
    "issue.created",
    "issue.updated",
    "issue.moved",
    "issue.archived",
    "issue.unarchived",
];
/// The event kinds that count as an edit of a plan document.
const PLAN: [&str; 2] = ["document.updated", "document.restored"];
/// The most cards a reason names.
const NAMED_CARDS: usize = 10;
/// The most changes a resume lists.
pub const MAX_CHANGES: usize = 200;

/// Why a workflow pauses itself.
struct Why {
    /// The name of the reason in the event.
    code: &'static str,
    /// What happened, in words.
    words: String,
    /// The events that set the pause off.
    events: Vec<i64>,
}

/// One change of the board or the plan document made while paused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    pub event_id: i64,
    pub kind: String,
    /// `KEY-n`; absent for the plan document.
    pub issue: Option<String>,
    /// The name of whoever did it.
    pub by: Option<String>,
    pub at: i64,
}

/// What changed since a pause began.
#[derive(Debug, Clone, Default)]
pub(crate) struct Changes {
    /// Oldest first; the newest [`MAX_CHANGES`].
    pub listed: Vec<Change>,
    /// How many older ones are left out.
    pub omitted: i64,
}

/// The name of the person who caused `event`; `None` for anyone else.
fn person(conn: &Connection, event: &Event) -> Result<Option<String>, StoreError> {
    let Some(actor) = event.actor else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT name FROM user WHERE id = ?1 AND kind = 'human'",
            [actor],
            |r| r.get(0),
        )
        .optional()?)
}

fn card_key(conn: &Connection, issue_id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT p.key || '-' || i.number FROM issue i JOIN project p ON p.id = i.project_id
             WHERE i.id = ?1",
            [issue_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn state_type(conn: &Connection, column: &Value) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT state_type FROM \"column\" WHERE id = ?1",
            [column.as_i64()],
            |r| r.get(0),
        )
        .optional()?)
}

/// A person closed, canceled or reassigned a card that had a run of the
/// workflow queued or going at that moment.
fn in_flight(
    conn: &Connection,
    workflow: &Workflow,
    event: &Event,
    name: &str,
) -> Result<Option<Why>, StoreError> {
    let (code, did) = match event.kind.as_str() {
        "issue.moved" => {
            let from = state_type(conn, &event.payload["from"]["column_id"])?;
            let to = state_type(conn, &event.payload["to"]["column_id"])?;
            if from == to {
                return Ok(None);
            }
            match to.as_deref() {
                Some("completed") => ("card_closed", "closed"),
                Some("canceled") => ("card_canceled", "canceled"),
                _ => return Ok(None),
            }
        }
        "issue.updated" if event.payload["changes"].get("assignee_id").is_some() => {
            ("card_reassigned", "reassigned")
        }
        _ => return Ok(None),
    };
    let run: Option<i64> = conn
        .query_row(
            "SELECT id FROM run
             WHERE workflow_id = ?1 AND issue_id = ?2 AND created <= ?3
               AND (finished IS NULL OR finished >= ?3)
               -- A check of the plan is no work on the card.
               AND workflow_link IS NOT ''
             ORDER BY id DESC LIMIT 1",
            params![workflow.id, event.entity_id, event.created],
            |r| r.get(0),
        )
        .optional()?;
    let Some(run) = run else {
        return Ok(None);
    };
    // The workflow ignores a held card.
    if crate::workflow_engine::held(conn, event.entity_id, workflow)? {
        return Ok(None);
    }
    let Some(card) = card_key(conn, event.entity_id)? else {
        return Ok(None);
    };
    Ok(Some(Why {
        code,
        words: format!("{name} {did} {card}, which had run {run} of this workflow in flight"),
        events: vec![event.id],
    }))
}

/// `event` completes a burst: as many changes by people to the project's board,
/// within the window ending with it, as the workflow allows.
fn burst(
    conn: &Connection,
    workflow: &Workflow,
    event: &Event,
    after: i64,
) -> Result<Option<Why>, StoreError> {
    let limit = &workflow.definition.burst;
    let wanted = usize::try_from(limit.changes).unwrap_or(usize::MAX);
    let cutoff = event
        .created
        .saturating_sub(limit.window_seconds.saturating_mul(1000));
    let mut stmt = conn.prepare(
        "SELECT e.id, e.time, e.kind, e.entity_kind, e.entity_id, e.project_id, e.payload_json,
                u.kind
         FROM event e LEFT JOIN user u ON u.id = e.actor_id
         WHERE e.id > ?1 AND e.id <= ?2 ORDER BY e.id DESC",
    )?;
    let mut rows = stmt.query([after, event.id])?;
    let mut events = Vec::new();
    let mut cards = Vec::new();
    while events.len() < wanted
        && let Some(row) = rows.next()?
    {
        if row.get::<_, i64>(1)? <= cutoff {
            break;
        }
        let kind: String = row.get(2)?;
        if row.get::<_, Option<i64>>(5)? != event.project_id
            || row.get::<_, String>(3)? != "issue"
            || !BOARD.contains(&kind.as_str())
            || row.get::<_, Option<String>>(7)?.as_deref() != Some("human")
            || is_imported(&serde_json::from_str(&row.get::<_, String>(6)?)?)
        {
            continue;
        }
        events.push(row.get(0)?);
        let issue: i64 = row.get(4)?;
        if !cards.contains(&issue) {
            cards.push(issue);
        }
    }
    if events.len() < wanted {
        return Ok(None);
    }
    events.reverse();
    let mut named = Vec::new();
    for issue in cards.iter().rev().take(NAMED_CARDS) {
        named.extend(card_key(conn, *issue)?);
    }
    let more = match cards.len().saturating_sub(NAMED_CARDS) {
        0 => String::new(),
        n => format!(" and {n} more cards"),
    };
    Ok(Some(Why {
        code: "burst",
        words: format!(
            "{wanted} changes by people to the board within {} seconds, on {}{more}",
            limit.window_seconds,
            named.join(", ")
        ),
        events,
    }))
}

fn reason_for(
    conn: &Connection,
    workflow: &Workflow,
    event: &Event,
    after: i64,
) -> Result<Option<Why>, StoreError> {
    let Some(name) = person(conn, event)? else {
        return Ok(None);
    };
    if event.entity_kind == "document" {
        let plan = workflow.definition.plan_document == Some(event.entity_id);
        // The document is named by id: its title may be private.
        return Ok((plan && PLAN.contains(&event.kind.as_str())).then(|| Why {
            code: "plan_document",
            words: format!(
                "{name} edited the plan document (document {})",
                event.entity_id
            ),
            events: vec![event.id],
        }));
    }
    if event.entity_kind != "issue" || !BOARD.contains(&event.kind.as_str()) {
        return Ok(None);
    }
    // The card says more than the count, so it is looked at first.
    match in_flight(conn, workflow, event, &name)? {
        Some(why) => Ok(Some(why)),
        None => burst(conn, workflow, event, after),
    }
}

/// Whether the workflow is paused and only a person may end the pause: a person
/// made it, or the workflow itself.
pub(crate) fn kept_for_people(conn: &Connection, workflow_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow w LEFT JOIN user u ON u.id = w.paused_by
                        WHERE w.id = ?1 AND w.paused_at IS NOT NULL AND u.kind IS NOT 'agent')",
        [workflow_id],
        |r| r.get(0),
    )?)
}

/// Pauses `workflow` if `event` gives a reason to, and tells the people who can
/// resume it. An agent's pause is taken over, so that no agent can end it.
pub(crate) fn check(
    tx: &Transaction<'_>,
    now: i64,
    workflow: &Workflow,
    event: &Event,
) -> Result<(), StoreError> {
    if is_imported(&event.payload) || kept_for_people(tx, workflow.id)? {
        return Ok(());
    }
    let after: i64 = tx.query_row(
        "SELECT MAX(since_event, auto_after) FROM workflow WHERE id = ?1",
        [workflow.id],
        |r| r.get(0),
    )?;
    if event.id <= after {
        return Ok(());
    }
    let Some(why) = reason_for(tx, workflow, event, after)? else {
        return Ok(());
    };
    let reason = format!("automatic: {}", why.words);
    tx.execute(
        "UPDATE workflow
         SET paused_at = ?1, paused_by = NULL, pause_reason = ?2,
             paused_after = CASE WHEN paused_at IS NULL THEN ?3 ELSE paused_after END
         WHERE id = ?4",
        params![now, reason, event.id, workflow.id],
    )?;
    let name = &workflow.definition.name;
    emit_as(
        tx,
        now,
        None,
        event.project_id,
        "workflow",
        workflow.id,
        "workflow.paused",
        &json!({
            "name": name,
            "reason": reason,
            "automatic": why.code,
            "changes": why.events,
            "stopped_runs": [],
        }),
    )?;
    let paused = crate::events::latest_event_id(tx)?;
    let card = (event.entity_kind == "issue").then_some(event.entity_id);
    crate::notifications::add_for_pause(
        tx,
        now,
        paused,
        card,
        &format!("workflow \"{name}\" paused: {reason}"),
    )
}

/// The changes of the project's board and of the plan document after event
/// `after`, by anyone.
pub(crate) fn changes_since(
    conn: &Connection,
    project_id: i64,
    plan_document: Option<i64>,
    after: i64,
) -> Result<Changes, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT e.id, e.kind, p.key || '-' || i.number, u.name, e.time
         FROM event e
         LEFT JOIN issue i ON e.entity_kind = 'issue' AND i.id = e.entity_id
         LEFT JOIN project p ON p.id = i.project_id
         LEFT JOIN user u ON u.id = e.actor_id
         WHERE e.id > ?1 AND e.project_id = ?2
           AND ((e.entity_kind = 'issue' AND e.kind IN (SELECT value FROM json_each(?3)))
                OR (e.entity_kind = 'document' AND e.entity_id = ?5
                    AND e.kind IN (SELECT value FROM json_each(?4))))
         ORDER BY e.id DESC",
    )?;
    let mut rows = stmt.query(params![
        after,
        project_id,
        serde_json::to_string(&BOARD)?,
        serde_json::to_string(&PLAN)?,
        plan_document
    ])?;
    let mut changes = Changes::default();
    while let Some(row) = rows.next()? {
        if changes.listed.len() == MAX_CHANGES {
            changes.omitted += 1;
            continue;
        }
        changes.listed.push(Change {
            event_id: row.get(0)?,
            kind: row.get(1)?,
            issue: row.get(2)?,
            by: row.get(3)?,
            at: row.get(4)?,
        });
    }
    changes.listed.reverse();
    Ok(changes)
}
