//! Runs the links of enabled agent workflows (see [`crate::workflows`]).
//!
//! One consumer, [`CONSUMER`], reads the event log. An event that matches a
//! link does not act at once: it becomes a pending **firing** that is due after
//! the link's settle time, and further events for the same link and card join
//! it. The firing, the (link, event) pairs and the cursor move are one
//! transaction. Once the engine has caught up with the log, a due firing looks
//! at the board **as it is then** and either acts or records why not; the run it
//! starts, the run's workflow markers and the firing's new state are again one
//! transaction. Events are hints, not commands.
//!
//! So far only `start_node` acts. Other actions, links that need confirmation
//! and batching nodes are refused with a reason.
//!
//! # Limits
//!
//! A firing carries its [`Origin`]: the links followed to cause its newest
//! event. A due firing that would pass a round limit or a budget ends as
//! `stopped_limit`, and the card gets one comment per limit. Only that path
//! stops.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::comments::{self, NewComment};
use crate::events::{self, Event, EventFilter, Start};
use crate::projects::{Rejection, emit_as};
use crate::runs;
use crate::workflows::{self, BatchMode, Link, LinkAction, Node, Workflow};

/// The name of the engine's cursor.
pub const CONSUMER: &str = "workflow-engine";

/// How often a link without any limit of its own or of the workflow may be
/// followed on one path, unless another link allows more: not every loop
/// through card events is a cycle the definition check can see.
pub const DEFAULT_ROUNDS: i64 = 10;

const DAY_MILLIS: i64 = 86_400_000;

/// What the engine asks of the runner: start the agent of a node on a card.
pub struct StartNode<'a> {
    pub agent_id: i64,
    pub project: &'a str,
    pub number: i64,
    /// The newest event of the firing: starting twice for it is one run.
    pub trigger_event_id: i64,
    /// The actor of that event.
    pub actor: Option<i64>,
    pub context_name: Option<&'a str>,
    /// To be written on the run with [`mark_run`] before its first message is
    /// rendered.
    pub mark: Mark<'a>,
}

/// Which workflow, node and link started a run.
#[derive(Debug, Clone, Copy)]
pub struct Mark<'a> {
    pub workflow_id: i64,
    pub version: i64,
    pub node: &'a str,
    pub link: &'a str,
    /// Links of this workflow followed to get here, this one included.
    pub round: i64,
    pub message: &'a str,
}

/// Starts runs inside the firing's transaction. The caller launches the runs
/// [`step`] returns once that transaction has committed.
pub trait NodeStarter {
    fn start_node(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartNode<'_>,
    ) -> Result<runs::Created, StoreError>;
}

/// What one [`step`] did.
#[derive(Debug, Default)]
pub struct Step {
    /// There may be more to do at once.
    pub more: bool,
    pub started: Vec<runs::Created>,
}

/// The link and node as they were when the event matched.
#[derive(Debug, Serialize, Deserialize)]
struct Body {
    link: Link,
    /// The target node; links without one are refused when due.
    node: Option<Node>,
    #[serde(default)]
    origin: Origin,
    /// The comment that told a person this firing hit a limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comment_id: Option<i64>,
}

/// The way through the links that led to a firing.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Origin {
    /// The first firing of this workflow run; absent when this one is it.
    root: Option<i64>,
    /// The links followed before this one, oldest first.
    path: Vec<String>,
}

/// The run of the workflow that caused `event`, if one did. A person's action
/// starts afresh; anything else is traced to a run as widely as possible,
/// because a missed cause is a loop without an end.
fn causing_run(
    conn: &Connection,
    workflow_id: i64,
    event: &Event,
    issue_id: i64,
) -> Result<Option<i64>, StoreError> {
    if event.entity_kind == "run" {
        let own: Option<i64> = conn
            .query_row(
                "SELECT id FROM run WHERE id = ?1 AND workflow_id = ?2",
                params![event.entity_id, workflow_id],
                |r| r.get(0),
            )
            .optional()?;
        if own.is_some() {
            return Ok(own);
        }
    }
    if let Some(actor) = event.actor {
        let person: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM user WHERE id = ?1 AND kind = 'human')",
            [actor],
            |r| r.get(0),
        )?;
        if person {
            return Ok(None);
        }
        // The agent may be acting on another card, or on one it just made.
        let active: Option<i64> = conn
            .query_row(
                "SELECT r.id FROM run r JOIN agent a ON a.id = r.agent_id
                 WHERE r.workflow_id = ?1 AND a.user_id = ?2 AND r.created <= ?3
                   AND (r.finished IS NULL OR r.finished >= ?3)
                 ORDER BY r.issue_id = ?4 DESC, r.id DESC LIMIT 1",
                params![workflow_id, actor, event.created, issue_id],
                |r| r.get(0),
            )
            .optional()?;
        if active.is_some() {
            return Ok(active);
        }
    }
    // The card's latest run of the workflow, unless a person has acted on the
    // card since it was created.
    Ok(conn
        .query_row(
            "SELECT r.id FROM run r
             WHERE r.workflow_id = ?1 AND r.issue_id = ?2 AND NOT EXISTS (
                 SELECT 1 FROM event e JOIN user u ON u.id = e.actor_id
                 WHERE u.kind = 'human' AND e.entity_kind = 'issue' AND e.entity_id = ?2
                   AND e.id <= ?3
                   AND e.id > COALESCE((SELECT MIN(c.id) FROM event c
                        WHERE c.entity_kind = 'run' AND c.entity_id = r.id), 0))
             ORDER BY r.id DESC LIMIT 1",
            params![workflow_id, issue_id, event.id],
            |r| r.get(0),
        )
        .optional()?)
}

fn origin_of(
    conn: &Connection,
    workflow_id: i64,
    event: &Event,
    issue_id: i64,
) -> Result<Origin, StoreError> {
    let Some(run_id) = causing_run(conn, workflow_id, event, issue_id)? else {
        return Ok(Origin::default());
    };
    let parent: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT id, link_key, body_json FROM workflow_firing
             WHERE run_id = ?1 AND workflow_id = ?2",
            params![run_id, workflow_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, link, body)) = parent else {
        return Ok(Origin::default());
    };
    let mut origin = serde_json::from_str::<Body>(&body)?.origin;
    origin.root.get_or_insert(id);
    origin.path.push(link);
    Ok(origin)
}

/// The limit that following `link` now would pass, in words. The words name
/// the limit and not the amount spent: one comment per card and wording.
fn limit_reached(
    conn: &Connection,
    now: i64,
    workflow: &Workflow,
    link_key: &str,
    matched: &Link,
    origin: &Origin,
) -> Result<Option<String>, StoreError> {
    let definition = &workflow.definition;
    // The limits as they are now, so that a person can raise them.
    let own = definition
        .links
        .iter()
        .find(|l| l.key == link_key)
        .unwrap_or(matched)
        .round_limit;
    let rounds = own.or(definition.round_limit).unwrap_or_else(|| {
        definition
            .links
            .iter()
            .filter_map(|l| l.round_limit)
            .fold(DEFAULT_ROUNDS, i64::max)
    });
    let followed = origin.path.iter().filter(|k| *k == link_key).count();
    if i64::try_from(followed).unwrap_or(i64::MAX) >= rounds {
        return Ok(Some(format!(
            "round limit of link \"{link_key}\" reached ({rounds})"
        )));
    }
    let budget = &definition.budget;
    let spent = |row: &rusqlite::Row<'_>| -> rusqlite::Result<(i64, i64)> {
        Ok((row.get(0)?, row.get(1)?))
    };
    let (day_runs, day_cost) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(cost_micros), 0) FROM run
         WHERE workflow_id = ?1 AND created > ?2",
        params![workflow.id, now.saturating_sub(DAY_MILLIS)],
        spent,
    )?;
    let (pass_runs, pass_cost) = match origin.root {
        Some(root) => conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(r.cost_micros), 0)
             FROM workflow_firing f JOIN run r ON r.id = f.run_id
             WHERE f.workflow_id = ?1
               AND (f.id = ?2 OR json_extract(f.body_json, '$.origin.root') = ?2)",
            params![workflow.id, root],
            spent,
        )?,
        None => (0, 0),
    };
    let budgets = [
        ("max_runs_per_day", budget.max_runs_per_day, day_runs),
        (
            "max_cost_micros_per_day",
            budget.max_cost_micros_per_day,
            day_cost,
        ),
        (
            "max_runs_per_workflow_run",
            budget.max_runs_per_workflow_run,
            pass_runs,
        ),
        (
            "max_cost_micros_per_workflow_run",
            budget.max_cost_micros_per_workflow_run,
            pass_cost,
        ),
    ];
    Ok(budgets.into_iter().find_map(|(name, max, used)| {
        let max = max?;
        (used >= max).then(|| format!("budget {name} reached ({max})"))
    }))
}

/// Tells people on the card that a path stopped, once per card and limit.
fn report_limit(tx: &Transaction<'_>, now: i64, due: &Due, reason: &str) -> Result<(), StoreError> {
    let told: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing
                        WHERE workflow_id = ?1 AND issue_id = ?2 AND state = 'stopped_limit'
                          AND reason = ?3 AND id <> ?4)",
        params![due.workflow_id, due.issue_id, reason, due.id],
        |r| r.get(0),
    )?;
    if told {
        return Ok(());
    }
    let (number, workflow): (i64, String) = tx.query_row(
        "SELECT i.number, f.workflow_name FROM workflow_firing f
         JOIN issue i ON i.id = f.issue_id WHERE f.id = ?1",
        [due.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let assignee: Option<String> = tx
        .query_row(
            "SELECT u.name FROM issue i JOIN user u ON u.id = i.assignee_id
             WHERE i.id = ?1 AND u.kind = 'human'",
            [due.issue_id],
            |r| r.get(0),
        )
        .optional()?;
    let mention = assignee.map(|n| format!("@{n} ")).unwrap_or_default();
    let body = format!(
        "{mention}Waiting for a person: workflow \"{workflow}\" stopped at link \"{}\": {reason}. \
         Raise the limit in the workflow or take the card over.",
        due.link_key
    );
    let actor = crate::automations::actor_principal(tx, now)?;
    let comment = comments::add_comment(
        tx,
        now,
        &actor,
        &due.project,
        number,
        NewComment { body, parent: None },
    )?;
    tx.execute(
        "UPDATE workflow_firing SET body_json = json_set(body_json, '$.comment_id', ?1)
         WHERE id = ?2",
        params![comment.id, due.id],
    )?;
    Ok(())
}

pub fn mark_run(tx: &Transaction<'_>, run_id: i64, mark: &Mark<'_>) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE run SET workflow_id = ?1, workflow_version = ?2, workflow_node = ?3,
                        workflow_link = ?4, workflow_round = ?5, workflow_message = ?6
         WHERE id = ?7",
        params![
            mark.workflow_id,
            mark.version,
            mark.node,
            mark.link,
            mark.round,
            mark.message,
            run_id
        ],
    )?;
    Ok(())
}

/// The first-message layer of the node that started the run, if it has one.
pub fn node_message(conn: &Connection, run_id: i64) -> Result<Option<String>, StoreError> {
    let message: Option<Option<String>> = conn
        .query_row(
            "SELECT workflow_message FROM run WHERE id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(message.flatten().filter(|m| !m.trim().is_empty()))
}

pub fn register_consumer(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    events::register_consumer(tx, now, CONSUMER, Start::Latest).map(|_| ())
}

/// Takes the next event after the cursor, or, when caught up, decides the
/// oldest due firing. One of the two per transaction.
pub fn step(tx: &Transaction<'_>, now: i64, starter: &dyn NodeStarter) -> Result<Step, StoreError> {
    if ingest(tx, now)? {
        return Ok(Step {
            more: true,
            started: Vec::new(),
        });
    }
    fire_due(tx, now, starter)
}

fn ingest(tx: &Transaction<'_>, now: i64) -> Result<bool, StoreError> {
    let cursor = events::get_cursor(tx, CONSUMER)?;
    let live: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow WHERE enabled = 1)",
        [],
        |r| r.get(0),
    )?;
    if !live {
        let latest = events::latest_event_id(tx)?;
        if latest > cursor.last_event_id {
            events::ack_background(tx, now, CONSUMER, latest)?;
        }
        return Ok(false);
    }
    let next = events::read_events(tx, cursor.last_event_id, Some(1), &EventFilter::default())?;
    let Some(event) = next.first() else {
        return Ok(false);
    };
    match_event(tx, now, event)?;
    events::ack_background(tx, now, CONSUMER, event.id)?;
    Ok(true)
}

/// A card as the engine compares it between the event and the action.
struct Card {
    number: i64,
    column_id: i64,
    assignee: Option<i64>,
    archived: bool,
}

fn card(conn: &Connection, issue_id: i64) -> Result<Option<Card>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT number, column_id, assignee_id, archived <> 0 FROM issue WHERE id = ?1",
            [issue_id],
            |r| {
                Ok(Card {
                    number: r.get(0)?,
                    column_id: r.get(1)?,
                    assignee: r.get(2)?,
                    archived: r.get(3)?,
                })
            },
        )
        .optional()?)
}

fn issue_of(conn: &Connection, event: &Event) -> Result<Option<i64>, StoreError> {
    match event.entity_kind.as_str() {
        "issue" => Ok(Some(event.entity_id)),
        "run" => Ok(conn
            .query_row(
                "SELECT issue_id FROM run WHERE id = ?1",
                [event.entity_id],
                |r| r.get(0),
            )
            .optional()?),
        _ => Ok(None),
    }
}

/// Whether `event` belongs to the work of node `from`: for a run event, a run
/// the node started; otherwise something the node's agent did on a card whose
/// latest run of this workflow is the node's.
fn comes_from(
    conn: &Connection,
    workflow: &Workflow,
    from: &str,
    event: &Event,
    issue_id: i64,
) -> Result<bool, StoreError> {
    if event.entity_kind == "run" {
        return Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM run
                            WHERE id = ?1 AND workflow_id = ?2 AND workflow_node = ?3)",
            params![event.entity_id, workflow.id, from],
            |r| r.get(0),
        )?);
    }
    let Some(node) = workflow.definition.nodes.iter().find(|n| n.key == from) else {
        return Ok(false);
    };
    let latest: Option<(String, i64)> = conn
        .query_row(
            "SELECT r.workflow_node, a.user_id FROM run r JOIN agent a ON a.id = r.agent_id
             WHERE r.workflow_id = ?1 AND r.issue_id = ?2 ORDER BY r.id DESC LIMIT 1",
            params![workflow.id, issue_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(latest.is_some_and(|(key, user)| key == node.key && event.actor == Some(user)))
}

fn match_event(tx: &Transaction<'_>, now: i64, event: &Event) -> Result<(), StoreError> {
    let Some(project_id) = event.project_id else {
        return Ok(());
    };
    if event.kind.starts_with("workflow.") || crate::projects::is_imported(&event.payload) {
        return Ok(());
    }
    // The engine's own limit comments must not set links off again.
    if let Some(comment) = event.payload["comment_id"].as_i64() {
        let own: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM workflow_firing
                            WHERE project_id = ?1 AND state = 'stopped_limit'
                              AND json_extract(body_json, '$.comment_id') = ?2)",
            [project_id, comment],
            |r| r.get(0),
        )?;
        if own {
            return Ok(());
        }
    }
    let Some(issue_id) = issue_of(tx, event)? else {
        return Ok(());
    };
    let Some(card) = card(tx, issue_id)? else {
        return Ok(());
    };
    let key: String = tx.query_row("SELECT key FROM project WHERE id = ?1", [project_id], |r| {
        r.get(0)
    })?;
    for workflow in workflows::enabled_workflows(tx, &key)? {
        let since: i64 = tx.query_row(
            "SELECT since_event FROM workflow WHERE id = ?1",
            [workflow.id],
            |r| r.get(0),
        )?;
        if event.id <= since {
            continue;
        }
        for link in workflow
            .definition
            .links
            .iter()
            .filter(|l| l.on == event.kind)
        {
            if let Some(from) = &link.from
                && !comes_from(tx, &workflow, from, event, issue_id)?
            {
                continue;
            }
            // A condition that cannot be read is left to the check when due,
            // which records why nothing happened.
            if matches!(
                crate::automations::condition_holds(tx, &link.condition, event),
                Ok(false)
            ) {
                continue;
            }
            record(tx, now, project_id, &workflow, link, event, issue_id, &card)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn record(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    workflow: &Workflow,
    link: &Link,
    event: &Event,
    issue_id: i64,
    card: &Card,
) -> Result<(), StoreError> {
    let seen: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing_event
                        WHERE workflow_id = ?1 AND link_key = ?2 AND event_id = ?3)",
        params![workflow.id, link.key, event.id],
        |r| r.get(0),
    )?;
    if seen {
        return Ok(());
    }
    let node = link
        .to
        .as_ref()
        .and_then(|to| workflow.definition.nodes.iter().find(|n| &n.key == to))
        .cloned();
    let mut body = Body {
        link: link.clone(),
        node,
        origin: origin_of(tx, workflow.id, event, issue_id)?,
        comment_id: None,
    };
    let settle = link.settle_millis();
    let waiting: Option<(i64, String)> = if settle == 0 {
        None
    } else {
        tx.query_row(
            "SELECT id, body_json FROM workflow_firing
             WHERE workflow_id = ?1 AND link_key = ?2 AND issue_id = ?3 AND state = 'pending'
             ORDER BY id LIMIT 1",
            params![workflow.id, link.key, issue_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    };
    // Joined events keep the longest way: a later one cannot shorten a loop.
    if let Some((_, earlier)) = &waiting {
        let earlier = serde_json::from_str::<Body>(earlier)?.origin;
        if earlier.path.len() > body.origin.path.len() {
            body.origin = earlier;
        }
    }
    let body = serde_json::to_string(&body)?;
    let firing = match waiting {
        // The due time stays: a busy card cannot put its action off for ever.
        Some((id, _)) => {
            tx.execute(
                "UPDATE workflow_firing
                 SET latest_event_id = ?1, events = events + 1, column_id = ?2,
                     assignee_id = ?3, workflow_version = ?4, body_json = ?5
                 WHERE id = ?6",
                params![
                    event.id,
                    card.column_id,
                    card.assignee,
                    workflow.version,
                    body,
                    id
                ],
            )?;
            id
        }
        None => {
            tx.execute(
                "INSERT INTO workflow_firing (workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, assignee_id, body_json, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, ?12, 'pending')",
                params![
                    workflow.id,
                    workflow.definition.name,
                    workflow.version,
                    link.key,
                    project_id,
                    issue_id,
                    event.id,
                    now,
                    now.saturating_add(settle),
                    card.column_id,
                    card.assignee,
                    body
                ],
            )?;
            tx.last_insert_rowid()
        }
    };
    tx.execute(
        "INSERT INTO workflow_firing_event (workflow_id, link_key, event_id, firing_id)
         VALUES (?1, ?2, ?3, ?4)",
        params![workflow.id, link.key, event.id, firing],
    )?;
    Ok(())
}

struct Due {
    id: i64,
    workflow_id: i64,
    /// The version `body` was taken from.
    version: i64,
    link_key: String,
    project_id: i64,
    project: String,
    issue_id: i64,
    event_id: i64,
    column_id: i64,
    assignee: Option<i64>,
    body: String,
}

/// Why a due firing did not act.
enum No {
    /// The board or the workflow moved on.
    Stale(String),
    Refused(String),
    /// A round limit or a budget: a person decides what happens next.
    Limit(String),
}

fn fire_due(tx: &Transaction<'_>, now: i64, starter: &dyn NodeStarter) -> Result<Step, StoreError> {
    let due = tx
        .query_row(
            "SELECT f.id, f.workflow_id, f.link_key, f.project_id, p.key, f.issue_id,
                    f.latest_event_id, f.column_id, f.assignee_id, f.body_json,
                    f.workflow_version
             FROM workflow_firing f JOIN project p ON p.id = f.project_id
             WHERE f.state = 'pending' AND f.due <= ?1 ORDER BY f.due, f.id LIMIT 1",
            [now],
            |r| {
                Ok(Due {
                    id: r.get(0)?,
                    workflow_id: r.get(1)?,
                    link_key: r.get(2)?,
                    project_id: r.get(3)?,
                    project: r.get(4)?,
                    issue_id: r.get(5)?,
                    event_id: r.get(6)?,
                    column_id: r.get(7)?,
                    assignee: r.get(8)?,
                    body: r.get(9)?,
                    version: r.get(10)?,
                })
            },
        )
        .optional()?;
    let Some(due) = due else {
        return Ok(Step::default());
    };
    tx.execute_batch("SAVEPOINT workflow_fire")?;
    let decision = act(tx, now, starter, &due);
    // Whatever did not end in a run leaves nothing behind but the record.
    if !matches!(decision, Ok(Ok(_))) {
        tx.execute_batch("ROLLBACK TO workflow_fire")?;
    }
    tx.execute_batch("RELEASE workflow_fire")?;
    let (state, reason, started) = match decision {
        Ok(Ok(created)) => ("fired", String::new(), Some(created)),
        Ok(Err(No::Stale(why))) => ("skipped_stale", why, None),
        Ok(Err(No::Refused(why))) => ("refused", why, None),
        Ok(Err(No::Limit(why))) => ("stopped_limit", why, None),
        Err(StoreError::Rejected(Rejection::Conflict(why) | Rejection::Forbidden(why))) => {
            ("refused", why, None)
        }
        Err(StoreError::Rejected(why)) => ("refused", why.to_string(), None),
        Err(err) => ("failed", err.to_string(), None),
    };
    let run_id = started.as_ref().map(|c| c.run.id);
    tx.execute(
        "UPDATE workflow_firing SET state = ?1, reason = ?2, run_id = ?3, decided = ?4
         WHERE id = ?5",
        params![state, reason, run_id, now, due.id],
    )?;
    if state == "stopped_limit" {
        report_limit(tx, now, &due, &reason)?;
    }
    let kind = match state {
        "fired" => "workflow.fired",
        "skipped_stale" => "workflow.skipped",
        _ => "workflow.refused",
    };
    emit_as(
        tx,
        now,
        None,
        Some(due.project_id),
        "workflow",
        due.workflow_id,
        kind,
        &json!({
            "firing_id": due.id,
            "link": due.link_key,
            "event_id": due.event_id,
            "state": state,
            "reason": reason,
            "run_id": run_id,
        }),
    )?;
    crate::failpoints::hit(crate::failpoints::Point::WorkflowMidFire);
    Ok(Step {
        more: true,
        started: started.into_iter().collect(),
    })
}

/// The card is in a completed or canceled column and its last move was by a
/// person, in an event newer than `after`.
fn closed_by_a_person(conn: &Connection, issue_id: i64, after: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM issue i JOIN \"column\" c ON c.id = i.column_id
             WHERE i.id = ?1 AND c.state_type IN ('completed', 'canceled')
               AND (SELECT u.kind = 'human' AND e.id > ?2
                    FROM event e JOIN user u ON u.id = e.actor_id
                    WHERE e.entity_kind = 'issue' AND e.entity_id = i.id
                      AND e.kind = 'issue.moved'
                    ORDER BY e.id DESC LIMIT 1))",
        params![issue_id, after],
        |r| r.get(0),
    )?)
}

fn act(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn NodeStarter,
    due: &Due,
) -> Result<Result<runs::Created, No>, StoreError> {
    let stale = |why: &str| Ok(Err(No::Stale(why.to_string())));
    let refused = |why: String| Ok(Err(No::Refused(why)));
    let body: Body = serde_json::from_str(&due.body)?;
    let Some(workflow) = workflows::enabled_workflows(tx, &due.project)?
        .into_iter()
        .find(|w| w.id == due.workflow_id)
    else {
        return stale("the workflow is off or was deleted");
    };
    let Some(card) = card(tx, due.issue_id)? else {
        return stale("the card is gone");
    };
    if card.archived {
        return stale("the card was archived");
    }
    if card.column_id != due.column_id {
        return stale("the card was moved or closed");
    }
    if card.assignee != due.assignee {
        return stale("the card was reassigned");
    }
    let found = events::read_events(tx, due.event_id - 1, Some(1), &EventFilter::default())?;
    let Some(event) = found.first().filter(|e| e.id == due.event_id) else {
        return stale("the event is no longer kept");
    };
    if !crate::automations::condition_holds(tx, &body.link.condition, event)? {
        return stale("the link's condition no longer holds");
    }
    // The card may have been closed before the engine read the event (after a
    // restart, say), and a card closed while a run was still going is unchanged
    // since the run ended: the comparison above sees neither.
    let closed_after = if event.entity_kind == "run" {
        0
    } else {
        event.id
    };
    if closed_by_a_person(tx, due.issue_id, closed_after)? {
        return stale("a person closed the card");
    }
    if event.entity_kind == "run" {
        let newer: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND id > ?2)",
            params![due.issue_id, event.entity_id],
            |r| r.get(0),
        )?;
        if newer {
            return stale("a newer run exists on the card");
        }
    }
    if body.link.requires_confirmation {
        return refused("links that need confirmation are not supported yet".into());
    }
    if body.link.action != LinkAction::StartNode {
        return refused("only the start_node action is supported yet".into());
    }
    let Some(node) = &body.node else {
        return refused("the link names no node".into());
    };
    if node.batch.mode != BatchMode::None {
        return refused("batching not supported yet".into());
    }
    if let Some(problem) = workflows::problems_now(tx, &workflow)?.first() {
        return refused(format!("{}: {}", problem.path, problem.message));
    }
    let agent_id: Option<i64> = tx
        .query_row(
            "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id
             WHERE u.name = ?1 COLLATE NOCASE",
            [&node.agent],
            |r| r.get(0),
        )
        .optional()?;
    let Some(agent_id) = agent_id else {
        return refused(format!("unknown agent {:?}", node.agent));
    };
    if let Some(limit) = limit_reached(tx, now, &workflow, &due.link_key, &body.link, &body.origin)?
    {
        return Ok(Err(No::Limit(limit)));
    }
    let round = i64::try_from(body.origin.path.len()).map_or(i64::MAX, |n| n.saturating_add(1));
    let created = starter.start_node(
        tx,
        now,
        &StartNode {
            agent_id,
            project: &due.project,
            number: card.number,
            trigger_event_id: due.event_id,
            actor: event.actor,
            context_name: node.context.as_deref(),
            mark: Mark {
                workflow_id: workflow.id,
                version: due.version,
                node: &node.key,
                link: &due.link_key,
                round,
                message: &node.message,
            },
        },
    )?;
    if created.duplicate {
        return refused(format!(
            "this event already started a run of agent {}",
            node.agent
        ));
    }
    Ok(Ok(created))
}
