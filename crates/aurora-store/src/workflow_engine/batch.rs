//! Batching nodes: one run for several results.
//!
//! A due firing whose target node batches passes the usual checks and then waits
//! in `workflow_batch_item`, still `pending`. A batch starts when the node has no
//! batch run queued or going and either its count is waiting or the window of the
//! oldest item has ended. Each item is checked again then; one that fails leaves
//! the batch and is decided like any due firing. When the run has ended, each
//! item is marked done or failed and leaves the table.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use super::{
    Body, Done, Due, Mark, NodeStarter, StartNode, Step, Target, act, card, load_due, record,
    round_of,
};
use crate::StoreError;
use crate::events::{self, Event, EventFilter};
use crate::outcome::RepoEvidence;
use crate::projects::emit_as;
use crate::runs::RunStatus;
use crate::workflow_marks::ItemMark;
use crate::workflows::{self, Batch, BatchMode, Link, Workflow};
use crate::{automations, workflow_check, workflow_plan};

/// The handoffs of one batch share this many characters, within the bounds below.
const HANDOFF_CHARS: usize = 40_000;
const MIN_HANDOFF_CHARS: usize = 400;
const MAX_HANDOFF_CHARS: usize = 4_000;

/// The batch setting of the node as it is now, if it batches.
pub(super) fn setting<'a>(workflow: &'a Workflow, node: &str) -> Option<&'a Batch> {
    workflow
        .definition
        .nodes
        .iter()
        .find(|n| n.key == node)
        .map(|n| &n.batch)
        .filter(|b| b.mode != BatchMode::None)
}

/// Puts a due firing that passed its checks among the waiting items.
pub(super) fn collect(
    tx: &Transaction<'_>,
    now: i64,
    due: &Due,
    node: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO workflow_batch_item (firing_id, workflow_id, node, added)
         VALUES (?1, ?2, ?3, ?4)",
        params![due.id, due.workflow_id, node, now],
    )?;
    tx.execute(
        "UPDATE workflow_firing SET reason = 'waiting for a batch' WHERE id = ?1",
        [due.id],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(due.project_id),
        "workflow",
        due.workflow_id,
        "workflow.batched",
        &json!({ "firing_id": due.id, "link": due.link_key, "node": node }),
    )?;
    crate::failpoints::hit(crate::failpoints::Point::WorkflowMidFire);
    Ok(())
}

struct Group {
    workflow_id: i64,
    node: String,
    project: String,
    waiting: i64,
    oldest: i64,
    project_id: i64,
    /// One of the waiting firings, to ask whether the workflow is paused.
    firing_id: i64,
}

/// Starts the first batch that is ready, if any.
pub(super) fn start_due(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn NodeStarter,
) -> Result<Step, StoreError> {
    let again = Step {
        more: true,
        started: Vec::new(),
    };
    // Items of a workflow that is off or gone are decided as due firings.
    let released = tx.execute(
        "DELETE FROM workflow_batch_item WHERE run_id IS NULL AND NOT EXISTS (
             SELECT 1 FROM workflow w WHERE w.id = workflow_id AND w.enabled = 1)",
        [],
    )?;
    if released > 0 {
        return Ok(again);
    }
    let groups = {
        let mut stmt = tx.prepare(
            "SELECT i.workflow_id, i.node, p.key, COUNT(*), MIN(i.added), p.id, MIN(f.id)
             FROM workflow_batch_item i
             JOIN workflow_firing f ON f.id = i.firing_id
             JOIN project p ON p.id = f.project_id
             JOIN workflow w ON w.id = i.workflow_id
             WHERE i.run_id IS NULL AND f.state = 'pending'
               AND w.validating_run IS NULL
               AND NOT EXISTS (SELECT 1 FROM run r
                   WHERE r.workflow_id = i.workflow_id AND r.workflow_node = i.node
                     AND r.workflow_batch IS NOT NULL
                     AND r.status IN ('queued', 'starting', 'running'))
             GROUP BY i.workflow_id, i.node
             ORDER BY MIN(i.added), i.node",
        )?;
        stmt.query_map([], |r| {
            Ok(Group {
                workflow_id: r.get(0)?,
                node: r.get(1)?,
                project: r.get(2)?,
                waiting: r.get(3)?,
                oldest: r.get(4)?,
                project_id: r.get(5)?,
                firing_id: r.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    for group in groups {
        // The batches of a paused workflow wait.
        if !super::gate::ask(tx, &super::WorkflowPause, group.project_id, group.firing_id)?
            .allowed()
        {
            continue;
        }
        let Some(workflow) = workflows::enabled_workflows(tx, &group.project)?
            .into_iter()
            .find(|w| w.id == group.workflow_id)
        else {
            continue;
        };
        let Some(batch) = setting(&workflow, &group.node) else {
            tx.execute(
                "DELETE FROM workflow_batch_item
                 WHERE run_id IS NULL AND workflow_id = ?1 AND node = ?2",
                params![group.workflow_id, group.node],
            )?;
            return Ok(again);
        };
        let cap = batch.effective_cap();
        let counted = batch.count.is_some_and(|c| group.waiting >= c.min(cap));
        let elapsed = batch
            .window_seconds
            .is_some_and(|s| group.oldest.saturating_add(s.saturating_mul(1000)) <= now);
        if !counted && !elapsed {
            continue;
        }
        let step = start(tx, now, starter, &workflow, &group.node, cap)?;
        if step.more {
            return Ok(step);
        }
    }
    Ok(Step::default())
}

/// One run for the oldest `cap` waiting items of the node. Does nothing while
/// each of their cards has an active run.
fn start(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn NodeStarter,
    workflow: &Workflow,
    node_key: &str,
    cap: i64,
) -> Result<Step, StoreError> {
    let again = Step {
        more: true,
        started: Vec::new(),
    };
    let ids = {
        let mut stmt = tx.prepare(
            "SELECT firing_id FROM workflow_batch_item
             WHERE run_id IS NULL AND workflow_id = ?1 AND node = ?2
             ORDER BY added, firing_id LIMIT ?3",
        )?;
        stmt.query_map(params![workflow.id, node_key, cap], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut items = Vec::with_capacity(ids.len());
    for id in ids {
        let due = load_due(tx, id)?;
        tx.execute_batch("SAVEPOINT workflow_item")?;
        // Never a block, so the rule limits do not come into it.
        let checked = act(tx, now, starter, &due, automations::Limits::default());
        let passes = matches!(checked, Ok(Ok(Done::Collect(_))));
        tx.execute_batch("ROLLBACK TO workflow_item")?;
        tx.execute_batch("RELEASE workflow_item")?;
        if !passes {
            tx.execute("DELETE FROM workflow_batch_item WHERE firing_id = ?1", [id])?;
            return Ok(again);
        }
        items.push(due);
    }
    let mut host = None;
    for due in &items {
        let busy: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1
                            AND status IN ('queued', 'starting', 'running')
                            AND question_id IS NULL)",
            [due.issue_id],
            |r| r.get(0),
        )?;
        if !busy {
            host = Some(due);
            break;
        }
    }
    let Some(host) = host else {
        return Ok(Step::default());
    };
    let number: i64 = tx.query_row(
        "SELECT number FROM issue WHERE id = ?1",
        [host.issue_id],
        |r| r.get(0),
    )?;
    let before = events::latest_event_id(tx)?;
    if let Some(needed) = workflow_check::needed(tx, host.project_id, workflow)? {
        tx.execute_batch("SAVEPOINT workflow_check")?;
        return match workflow_check::start(tx, now, starter, &host.project, number, &needed) {
            Ok(created) => {
                tx.execute_batch("RELEASE workflow_check")?;
                Ok(Step {
                    more: true,
                    started: vec![created],
                })
            }
            Err(err) => {
                tx.execute_batch("ROLLBACK TO workflow_check")?;
                tx.execute_batch("RELEASE workflow_check")?;
                refuse(tx, now, &items, &err.to_string())?;
                Ok(again)
            }
        };
    }
    // The longest way of any item counts: a batch cannot shorten a loop.
    let mut round = 1;
    for due in &items {
        let body: Body = serde_json::from_str(&due.body)?;
        round = round.max(round_of(workflow.id, &body.origin));
    }
    let Some(node) = workflow.definition.nodes.iter().find(|n| n.key == node_key) else {
        return Ok(Step::default());
    };
    let agent: Option<i64> = tx
        .query_row(
            "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id
             WHERE u.name = ?1 COLLATE NOCASE",
            [&node.agent],
            |r| r.get(0),
        )
        .optional()?;
    let Some(agent_id) = agent else {
        refuse(tx, now, &items, &format!("unknown agent {:?}", node.agent))?;
        return Ok(again);
    };
    let list = list(tx, &items)?;
    let found = events::read_events(tx, host.event_id - 1, Some(1), &EventFilter::default())?;
    let actor = found.first().and_then(|e| e.actor);
    let validated = workflow_plan::validated(tx, workflow.id)?.map(|v| v.version);
    tx.execute_batch("SAVEPOINT workflow_batch")?;
    let started = starter.start_node(
        tx,
        now,
        &StartNode {
            question: None,
            agent_id,
            project: &host.project,
            number,
            trigger_event_id: Some(host.event_id),
            actor,
            context_name: node.context.as_deref(),
            mark: Mark {
                workflow_id: workflow.id,
                version: host.version,
                node: Some(&node.key),
                link: &host.link_key,
                round,
                message: &node.message,
                plan_version: validated.as_deref(),
                batch: Some(&list),
            },
        },
    );
    let created = match started {
        Ok(created) if !created.duplicate => {
            tx.execute_batch("RELEASE workflow_batch")?;
            created
        }
        other => {
            tx.execute_batch("ROLLBACK TO workflow_batch")?;
            tx.execute_batch("RELEASE workflow_batch")?;
            // Only the host's event is a repeat: the others still wait.
            match other {
                Ok(_) => {
                    let why = format!("this event already started a run of agent {}", node.agent);
                    refuse(tx, now, std::slice::from_ref(host), &why)?;
                }
                Err(err) => refuse(tx, now, &items, &err.to_string())?,
            }
            return Ok(again);
        }
    };
    let run_id = created.run.id;
    // The run's own events are on the host's path; the others are found by `run_id`.
    tx.execute(
        "INSERT INTO workflow_firing_event (workflow_id, link_key, event_id, firing_id)
         SELECT 0, '', id, ?1 FROM event WHERE id > ?2",
        params![host.id, before],
    )?;
    for (at, due) in items.iter().enumerate() {
        tx.execute(
            "UPDATE workflow_batch_item SET run_id = ?1 WHERE firing_id = ?2",
            params![run_id, due.id],
        )?;
        // The number the first message gives the item, which its mark names.
        tx.execute(
            "UPDATE workflow_firing
             SET body_json = json_set(body_json, '$.item', json_object('number', ?1))
             WHERE id = ?2",
            params![at as i64 + 1, due.id],
        )?;
        decide(tx, now, due, "fired", "", Some(run_id))?;
    }
    crate::failpoints::hit(crate::failpoints::Point::WorkflowMidFire);
    Ok(Step {
        more: true,
        started: vec![created],
    })
}

fn refuse(tx: &Transaction<'_>, now: i64, items: &[Due], why: &str) -> Result<(), StoreError> {
    for due in items {
        tx.execute(
            "DELETE FROM workflow_batch_item WHERE firing_id = ?1",
            [due.id],
        )?;
        decide(tx, now, due, "refused", why, None)?;
    }
    Ok(())
}

fn decide(
    tx: &Transaction<'_>,
    now: i64,
    due: &Due,
    state: &str,
    reason: &str,
    run_id: Option<i64>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE workflow_firing SET state = ?1, reason = ?2, run_id = ?3, decided = ?4
         WHERE id = ?5",
        params![state, reason, run_id, now, due.id],
    )?;
    let kind = if state == "fired" {
        "workflow.fired"
    } else {
        "workflow.refused"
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
    Ok(())
}

/// The items as the run's first message lists them: card, commit and handoff.
/// The commit is that of the run whose end set the item off, else of the card's
/// latest run that recorded one; the handoff is the last comment of that run's
/// agent on the card, else of any agent.
fn list(tx: &Transaction<'_>, items: &[Due]) -> Result<String, StoreError> {
    let limit = (HANDOFF_CHARS / items.len().max(1)).clamp(MIN_HANDOFF_CHARS, MAX_HANDOFF_CHARS);
    let mut out = format!(
        "## Batch\nThis run takes {} result(s) at once.\n",
        items.len()
    );
    for (at, due) in items.iter().enumerate() {
        let (number, title): (i64, String) = tx.query_row(
            "SELECT number, title FROM issue WHERE id = ?1",
            [due.issue_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let source: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT r.id, r.repo_evidence FROM run r
                 WHERE r.issue_id = ?1 AND (
                     r.id = (SELECT entity_id FROM event WHERE id = ?2 AND entity_kind = 'run')
                     OR (NOT EXISTS (SELECT 1 FROM event WHERE id = ?2 AND entity_kind = 'run')
                         AND r.repo_evidence IS NOT NULL))
                 ORDER BY r.id DESC LIMIT 1",
                params![due.issue_id, due.event_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let commit = source
            .as_ref()
            .and_then(|(_, raw)| raw.as_deref())
            .and_then(|raw| serde_json::from_str::<RepoEvidence>(raw).ok())
            .and_then(|e| {
                let subject = e.last_subject.unwrap_or_default();
                e.last_commit.map(|c| format!("{c} {subject}"))
            });
        let handoff: Option<String> = tx
            .query_row(
                "SELECT c.body FROM comment c JOIN user u ON u.id = c.author_id
                 WHERE c.issue_id = ?1 AND c.deleted IS NULL AND u.kind = 'agent'
                 ORDER BY c.author_id IS (SELECT a.user_id FROM run r
                              JOIN agent a ON a.id = r.agent_id WHERE r.id = ?2) DESC,
                          c.id DESC LIMIT 1",
                params![due.issue_id, source.as_ref().map(|s| s.0)],
                |r| r.get(0),
            )
            .optional()?;
        out.push_str(&format!(
            "\n### {}. {}-{number}: {title}\nCommit: {}\n",
            at + 1,
            due.project,
            commit.as_deref().map_or("none recorded", str::trim),
        ));
        match handoff {
            None => out.push_str("Handoff: none\n"),
            Some(text) => {
                out.push_str("Handoff:\n");
                let cut: String = text.chars().take(limit).collect();
                // Quoted, so that a handoff cannot pose as a part of the list.
                for line in cut.lines() {
                    out.push_str(&format!("> {line}\n"));
                }
                if cut.len() < text.len() {
                    out.push_str("(cut; read the card for the rest)\n");
                }
            }
        }
    }
    out.push_str(
        "\nEnd your answer with one line per item and nothing after them, either \
         `ITEM <number>: DONE` or `ITEM <number>: FAILED <why>`. An item without its line counts \
         as failed, and so does every item if the run does not succeed.\n",
    );
    Ok(out)
}

/// Whether `link` is the one failed items of its batching node go back along.
/// Only a failed item follows it, whatever events it names.
pub(super) fn is_failed_link(workflow: &Workflow, link: &Link) -> bool {
    link.from
        .as_deref()
        .and_then(|node| setting(workflow, node))
        .is_some_and(|b| b.failed_link.as_deref() == Some(link.key.as_str()))
}

/// Whether the run `event` is about marked an item of this card as failed: its
/// end then says nothing good about the card.
pub(super) fn failed_here(
    conn: &Connection,
    event: &Event,
    issue_id: i64,
) -> Result<bool, StoreError> {
    if event.entity_kind != "run" {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing
                        WHERE run_id = ?1 AND issue_id = ?2
                          AND json_extract(body_json, '$.item.mark') = 'failed')",
        [event.entity_id, issue_id],
        |r| r.get(0),
    )?)
}

struct Ended {
    firing: i64,
    workflow_id: i64,
    node: String,
    project_id: i64,
    issue_id: i64,
    number: Option<i64>,
    succeeded: bool,
    detail: Option<String>,
}

/// Marks each item of the batch run that `event` ends, as its answer says, and
/// sends every failed one along the node's `failed_link` on the item's own card.
/// All in the transaction that takes the event, so it happens once.
pub(super) fn settle(
    tx: &Transaction<'_>,
    now: i64,
    project: &str,
    event: &Event,
) -> Result<(), StoreError> {
    let items = {
        let mut stmt = tx.prepare(
            "SELECT f.id, i.workflow_id, i.node, f.project_id, f.issue_id,
                    json_extract(f.body_json, '$.item.number'), r.status = ?2, r.outcome_detail
             FROM workflow_batch_item i
             JOIN workflow_firing f ON f.id = i.firing_id
             JOIN run r ON r.id = i.run_id
             WHERE i.run_id = ?1 ORDER BY i.added, i.firing_id",
        )?;
        stmt.query_map(params![event.entity_id, RunStatus::Succeeded], |r| {
            Ok(Ended {
                firing: r.get(0)?,
                workflow_id: r.get(1)?,
                node: r.get(2)?,
                project_id: r.get(3)?,
                issue_id: r.get(4)?,
                number: r.get(5)?,
                succeeded: r.get(6)?,
                detail: r.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    for item in items {
        let failed = why_failed(&item)?;
        let (mark, kind) = match failed {
            None => ("done", "workflow.item_done"),
            Some(_) => ("failed", "workflow.item_failed"),
        };
        let reason = match &failed {
            None => "batch item done".to_string(),
            Some(why) => format!("batch item failed: {why}"),
        };
        tx.execute(
            "UPDATE workflow_firing
             SET reason = ?1, body_json = json_set(body_json, '$.item.mark', ?2)
             WHERE id = ?3",
            params![reason, mark, item.firing],
        )?;
        tx.execute(
            "DELETE FROM workflow_batch_item WHERE firing_id = ?1",
            [item.firing],
        )?;
        // The agent's words stay on the run and the firing.
        emit_as(
            tx,
            now,
            None,
            Some(item.project_id),
            "workflow",
            item.workflow_id,
            kind,
            &json!({
                "firing_id": item.firing,
                "node": item.node,
                "run_id": event.entity_id,
                "issue_id": item.issue_id,
            }),
        )?;
        let marked = events::latest_event_id(tx)?;
        // Written by the item's firing: what follows is on that item's way.
        tx.execute(
            "INSERT INTO workflow_firing_event (workflow_id, link_key, event_id, firing_id)
             VALUES (0, '', ?1, ?2)",
            [marked, item.firing],
        )?;
        if failed.is_some() {
            send_back(tx, now, project, event.id, marked, &item)?;
        }
    }
    Ok(())
}

fn why_failed(item: &Ended) -> Result<Option<String>, StoreError> {
    if !item.succeeded {
        return Ok(Some("the run did not succeed".into()));
    }
    let marks: Vec<ItemMark> = match &item.detail {
        Some(raw) => {
            let mut detail: Value = serde_json::from_str(raw)?;
            match detail["batch_marks"].take() {
                Value::Null => Vec::new(),
                found => serde_json::from_value(found)?,
            }
        }
        None => Vec::new(),
    };
    let mine = || marks.iter().filter(|m| Some(m.item) == item.number);
    // Of two lines for one item, a failure wins.
    Ok(match mine().find(|m| m.failed) {
        Some(mark) => Some(mark.reason.clone()),
        None if mine().next().is_some() => None,
        None => Some("the answer did not mark it".into()),
    })
}

/// A pending firing of the failed link for the item's card, decided like any
/// other when due.
fn send_back(
    tx: &Transaction<'_>,
    now: i64,
    project: &str,
    ended: i64,
    marked: i64,
    item: &Ended,
) -> Result<(), StoreError> {
    let Some(workflow) = workflows::enabled_workflows(tx, project)?
        .into_iter()
        .find(|w| w.id == item.workflow_id)
    else {
        return Ok(());
    };
    // As for any event: nothing from before the workflow was last turned on.
    let since: i64 = tx.query_row(
        "SELECT since_event FROM workflow WHERE id = ?1",
        [workflow.id],
        |r| r.get(0),
    )?;
    let Some(link) = workflow
        .definition
        .links
        .iter()
        .find(|l| l.from.as_ref() == Some(&item.node) && is_failed_link(&workflow, l))
    else {
        return Ok(());
    };
    let found = events::read_events(tx, marked - 1, Some(1), &EventFilter::default())?;
    let (Some(event), Some(card)) = (found.first(), card(tx, item.issue_id)?) else {
        return Ok(());
    };
    if ended <= since
        || matches!(
            automations::condition_holds(tx, &link.condition, event),
            Ok(false)
        )
    {
        return Ok(());
    }
    record(
        tx,
        now,
        item.project_id,
        &workflow,
        link,
        event,
        Target::Card(item.issue_id, &card),
    )
}
