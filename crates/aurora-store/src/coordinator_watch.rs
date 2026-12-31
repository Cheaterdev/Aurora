//! What the coordinator does about one of its cards that has stopped: it starts
//! its team once more, and after that asks a person, in the inbox.
//!
//! A card has stopped when it is in an unstarted or started column, its agent
//! team has run it before, no run of it is queued or going, and nothing else
//! already says what it waits for (a blocker, an open question, an inbox item,
//! a validation or a workflow link still to come). A run that failed counts at
//! once; any other end only after [`STALL_AFTER`], so that whatever acts on a
//! finished run has had its turn. A run that a person canceled, one stopped by
//! a budget and one that left a change waiting are not repeated: those are
//! asked about straight away.
//!
//! A card with no run at all is left alone: someone may be working on it
//! outside Aurora.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::coordinator::{Request, SCOPED, Starter};
use crate::projects::{Project, emit};
use crate::{auth::Principal, runs};

pub const STALL_AFTER: i64 = 10 * 60 * 1000;

/// Who the coordinator acts as, where and when.
pub(crate) struct At<'a> {
    pub now: i64,
    pub actor: &'a Principal,
    pub project: &'a Project,
    /// The card's cycle; none for the work of an approved plan.
    pub cycle: Option<i64>,
}

/// A stopped card and what is next for it.
pub(crate) struct Stopped {
    pub id: i64,
    pub number: i64,
    pub title: String,
    pub cycle: Option<i64>,
    pub next: Next,
}

pub(crate) enum Next {
    /// Its team is started once more.
    Retry { agent: i64, why: String },
    /// A person is asked, or a model decides in their place. `repeatable`
    /// says the card's end is one that may be tried again.
    Ask {
        run: i64,
        question: String,
        repeatable: bool,
    },
    /// The question was put; the card is a person's now.
    Asked,
}

struct Row {
    id: i64,
    number: i64,
    title: String,
    team: String,
    agent: i64,
    run: i64,
    active: bool,
    outcome: Option<String>,
    reason: Option<String>,
    dismissed: bool,
    since: i64,
    retried: bool,
    asked: bool,
    cycle: Option<i64>,
}

/// The stopped cards of the project, in board order. `blocked` are the cards
/// with an open blocker.
pub(crate) fn stopped(
    conn: &Connection,
    project: &Project,
    blocked: &HashSet<i64>,
    now: i64,
) -> Result<Vec<Stopped>, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SCOPED}
         SELECT i.id, i.number, i.title, u.name, a.id, r.id,
                r.status IN ('queued', 'starting', 'running'),
                r.outcome, r.outcome_reason, r.dismissed IS NOT NULL,
                MAX(COALESCE(r.finished, r.created), i.updated),
                f.retried IS NOT NULL, f.asked IS NOT NULL, m.cycle_id
         FROM scoped m JOIN issue i ON i.id = m.issue_id
         JOIN \"column\" c ON c.id = i.column_id
         JOIN user u ON u.id = i.assignee_id AND u.disabled = 0
         JOIN agent a ON a.user_id = u.id AND a.enabled = 1
         JOIN agent_project ap ON ap.agent_id = a.id AND ap.project_id = i.project_id
         JOIN run r ON r.id = (SELECT MAX(x.id) FROM run x
                               WHERE x.issue_id = i.id AND x.question_id IS NULL)
         LEFT JOIN coordinator_follow f ON f.cycle_id IS m.cycle_id AND f.issue_id = i.id
         WHERE i.archived = 0 AND c.state_type IN ('unstarted', 'started')
           AND NOT EXISTS (SELECT 1 FROM issue s JOIN \"column\" sc ON sc.id = s.column_id
                           WHERE s.parent_id = i.id AND s.archived = 0
                             AND sc.state_type <> 'canceled')
         ORDER BY i.position, i.number"
    ))?;
    let rows = stmt
        .query_map([project.id], |r| {
            Ok(Row {
                id: r.get(0)?,
                number: r.get(1)?,
                title: r.get(2)?,
                team: r.get(3)?,
                agent: r.get(4)?,
                run: r.get(5)?,
                active: r.get(6)?,
                outcome: r.get(7)?,
                reason: r.get(8)?,
                dismissed: r.get(9)?,
                since: r.get(10)?,
                retried: r.get(11)?,
                asked: r.get(12)?,
                cycle: r.get(13)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let elsewhere = crate::inbox::asked_elsewhere(conn, &project.key)?;
    let mut found = Vec::new();
    for row in rows {
        // A dismissed run is a person's word that nothing is to be done.
        if row.active || row.dismissed && !row.asked || blocked.contains(&row.id) {
            continue;
        }
        let next = if row.asked {
            Next::Asked
        } else {
            if elsewhere.contains(&row.number) || pending(conn, row.id)? {
                continue;
            }
            let outcome = row.outcome.as_deref().unwrap_or_default();
            let failed = matches!(outcome, "failed" | "interrupted" | "limit_reached");
            if !failed && now - row.since < STALL_AFTER {
                continue;
            }
            next(conn, &row, outcome, failed)?
        };
        found.push(Stopped {
            id: row.id,
            number: row.number,
            title: row.title,
            cycle: row.cycle,
            next,
        });
    }
    Ok(found)
}

/// Whether something is still to happen to the card by itself, or it has an
/// open question of its own.
fn pending(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM issue_readiness
                        WHERE issue_id = ?1 AND open_question IS NOT NULL)
             OR EXISTS (SELECT 1 FROM validation_run v
                        JOIN change_revision cr ON cr.id = v.revision_id
                        JOIN change ch ON ch.id = cr.change_id
                        WHERE ch.issue_id = ?1 AND v.state IN ('queued', 'running'))
             OR EXISTS (SELECT 1 FROM workflow_firing
                        WHERE issue_id = ?1 AND state = 'pending')",
        [issue_id],
        |r| r.get(0),
    )?)
}

fn next(conn: &Connection, row: &Row, outcome: &str, failed: bool) -> Result<Next, StoreError> {
    let change: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM change
                        WHERE issue_id = ?1 AND state IN ('open', 'published'))",
        [row.id],
        |r| r.get(0),
    )?;
    let mut happened = match outcome {
        "failed" => format!("The run of {} failed", row.team),
        "interrupted" => format!("The run of {} was interrupted", row.team),
        "limit_reached" => format!("The run of {} hit the provider's usage limit", row.team),
        "canceled" => format!("The run of {} was canceled", row.team),
        "stopped_by_budget" => format!("The run of {} was stopped by a budget", row.team),
        _ => format!("The run of {} ended and the card is not finished", row.team),
    };
    if let Some(reason) = row.reason.as_deref().filter(|r| !r.is_empty() && failed) {
        happened.push_str(&format!(" ({reason})"));
    }
    let repeat = match outcome {
        "canceled" | "stopped_by_budget" => false,
        "success" => !change,
        _ => true,
    };
    if repeat && !row.retried {
        return Ok(Next::Retry {
            agent: row.agent,
            why: happened,
        });
    }
    let question = if row.retried {
        format!(
            "{happened}, and it was already tried once more. Should it be fixed and started \
             again, or set aside?"
        )
    } else if outcome == "success" {
        format!(
            "{happened}: its change still waits. Should the change be taken, or the card be \
             started again?"
        )
    } else {
        format!("{happened}. Should it be started again, or set aside?")
    };
    Ok(Next::Ask {
        run: row.run,
        question,
        repeatable: repeat,
    })
}

/// Records and announces the question.
pub(crate) fn ask(
    tx: &Transaction<'_>,
    at: &At<'_>,
    card: &Stopped,
    run: i64,
    question: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO coordinator_follow (cycle_id, issue_id, asked, asked_run_id, question)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (IFNULL(cycle_id, 0), issue_id) DO UPDATE SET
             asked = excluded.asked, asked_run_id = excluded.asked_run_id,
             question = excluded.question",
        params![at.cycle, card.id, at.now, run, question],
    )?;
    emit(
        tx,
        at.now,
        at.actor,
        at.project.id,
        "coordinator",
        at.project.id,
        "coordinator.asked",
        &json!({ "issue_id": card.id, "number": card.number, "run_id": run }),
    )?;
    Ok(())
}

/// Starts the team once more and records that the card had its retry.
pub(crate) fn retry(
    tx: &Transaction<'_>,
    at: &At<'_>,
    card: &Stopped,
    agent: i64,
    starter: &dyn Starter,
) -> Result<runs::Created, StoreError> {
    let created = starter.start(
        tx,
        at.now,
        &Request {
            agent_id: agent,
            project: &at.project.key,
            number: card.number,
            trigger_event_id: None,
            actor: at.actor.user_id,
        },
    )?;
    tx.execute(
        "INSERT INTO coordinator_follow (cycle_id, issue_id, retried, retry_run_id)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (IFNULL(cycle_id, 0), issue_id) DO UPDATE SET
             retried = excluded.retried, retry_run_id = excluded.retry_run_id",
        params![at.cycle, card.id, at.now, created.run.id],
    )?;
    emit(
        tx,
        at.now,
        at.actor,
        at.project.id,
        "coordinator",
        at.project.id,
        "coordinator.retried",
        &json!({ "issue_id": card.id, "number": card.number, "run_id": created.run.id }),
    )?;
    Ok(created)
}

/// The open question's words for a card, for the cycle page.
pub(crate) fn question_of(
    conn: &Connection,
    cycle: Option<i64>,
    issue_id: i64,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT question FROM coordinator_follow WHERE cycle_id IS ?1 AND issue_id = ?2",
            params![cycle, issue_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}
