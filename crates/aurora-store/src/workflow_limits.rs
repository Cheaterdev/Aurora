//! What a workflow node limits: the key of a run the node started may do only
//! what the node's rights and scope allow, on top of what the agent itself may
//! do. Nothing here ever grants anything.
//!
//! The node counts as it was when the run was set off **and** as it is now, so
//! an edit during a run can take a right away but never add one. When either
//! cannot be found (the workflow or node was deleted), the run may do nothing.
//!
//! A run set off by a mention or an assignment that a limited run wrote, or by
//! an automation answering a limited run, is held to the same limits, and so on
//! down the chain. They travel on the event (`set_off_under`), written in the
//! transaction of the change itself, so there is no moment at which the event
//! exists without them.
//!
//! A refused call is recorded as `run.access_refused` on the run, once per run
//! and reason, so a retrying agent does not fill the log.

use std::future::Future;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::sha256_hex;
use crate::events::Event;
use crate::projects::emit_as;
use crate::workflows::{self, Node, NodeScope};

pub const REFUSED_EVENT: &str = "run.access_refused";

/// The event payload field that holds the limits of the run that wrote it.
pub(crate) const CARRIED: &str = "set_off_under";

tokio::task_local! {
    static CALLER: (i64, Value);
}

/// Runs `call`, made with the key of a limited run, so that the events it
/// writes carry the limits to any run they set off.
pub async fn writing_under<F: Future>(limits: &RunLimits, call: F) -> F::Output {
    CALLER
        .scope((limits.run_id, json!(limits.held)), call)
        .await
}

/// The run whose key the calling task acts with, when it is a limited one.
pub fn calling_run() -> Option<i64> {
    caller().map(|(run, _)| run)
}

/// The run and the limits [`writing_under`] holds for the calling task.
pub(crate) fn caller() -> Option<(i64, Value)> {
    CALLER.try_with(Clone::clone).ok()
}

/// The limits to pass on to whatever is done in answer to `event`: those it
/// carries and, for the event of a limited run, those of that run.
pub(crate) fn answering(conn: &Connection, event: &Event) -> Result<Option<Value>, StoreError> {
    if let Some(carried) = event.payload.get(CARRIED) {
        return Ok(Some(carried.clone()));
    }
    if event.entity_kind != "run" {
        return Ok(None);
    }
    Ok(of_run(conn, event.entity_id)?.map(|limits| json!(limits.held)))
}

/// One node's limits at one moment. All that a run holds apply together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Held {
    workflow_id: i64,
    /// The workflow's project: the card numbers of a scope are its.
    home: String,
    node: String,
    rights: Vec<String>,
    scope: NodeScope,
}

impl Held {
    fn of(workflow_id: i64, home: &str, node: Node) -> Held {
        Held {
            workflow_id,
            home: home.to_string(),
            node: node.key,
            rights: node.rights,
            scope: node.scope,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLimits {
    pub run_id: i64,
    pub workflow: String,
    pub node: String,
    project_id: i64,
    /// Never empty; an empty list allows nothing.
    held: Vec<Held>,
}

impl RunLimits {
    pub fn has(&self, right: &str) -> bool {
        !self.held.is_empty()
            && self
                .held
                .iter()
                .all(|h| h.rights.iter().any(|r| r == right))
    }

    /// The agent's own projects that every scope leaves.
    pub fn narrow_projects(&self, own: &[String]) -> Vec<String> {
        if self.held.is_empty() {
            return Vec::new();
        }
        own.iter()
            .filter(|key| self.held.iter().all(|h| in_projects(&h.scope, key)))
            .cloned()
            .collect()
    }

    /// Whether a scope names cards or labels, so that only single cards in it
    /// can be shown.
    pub fn narrows_cards(&self) -> bool {
        self.held.is_empty()
            || self
                .held
                .iter()
                .any(|h| !h.scope.cards.is_empty() || !h.scope.labels.is_empty())
    }

    pub fn covers_card(
        &self,
        conn: &Connection,
        project: &str,
        number: i64,
    ) -> Result<bool, StoreError> {
        for held in &self.held {
            if !node_covers(conn, &held.scope, &held.home, project, number)? {
                return Ok(false);
            }
        }
        Ok(!self.held.is_empty())
    }
}

fn in_projects(scope: &NodeScope, key: &str) -> bool {
    scope.projects.is_empty() || scope.projects.iter().any(|p| p == key)
}

/// Whether a card is in a node's scope. `home` is the workflow's project.
pub(crate) fn node_covers(
    conn: &Connection,
    scope: &NodeScope,
    home: &str,
    project: &str,
    number: i64,
) -> Result<bool, StoreError> {
    if !in_projects(scope, project) {
        return Ok(false);
    }
    if !scope.cards.is_empty() && (project != home || !scope.cards.contains(&number)) {
        return Ok(false);
    }
    if scope.labels.is_empty() {
        return Ok(true);
    }
    let mut stmt = conn.prepare(
        "SELECT l.label_id FROM issue_label l
         JOIN issue i ON i.id = l.issue_id JOIN project p ON p.id = i.project_id
         WHERE p.key = ?1 AND i.number = ?2",
    )?;
    let labels = stmt
        .query_map(params![project, number], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(labels.iter().any(|label| scope.labels.contains(label)))
}

/// The limits of the run an API key was made for; `None` for every other key
/// and for a run that nothing limits.
pub fn for_key(conn: &Connection, key: &str) -> Result<Option<RunLimits>, StoreError> {
    let run: Option<i64> = conn
        .query_row(
            "SELECT r.id FROM api_key k JOIN run r ON r.key_id = k.id WHERE k.key_hash = ?1",
            [sha256_hex(key)],
            |r| r.get(0),
        )
        .optional()?;
    match run {
        Some(run) => of_run(conn, run),
        None => Ok(None),
    }
}

pub(crate) fn of_run(conn: &Connection, run_id: i64) -> Result<Option<RunLimits>, StoreError> {
    type Found = (
        Option<i64>,
        Option<String>,
        Option<i64>,
        i64,
        String,
        Option<String>,
    );
    // An automation writes what it passes on onto the run's own creation. The
    // run of a workflow link takes nothing from the event that set the link
    // off: the link's node says what it may do.
    let found: Option<Found> = conn
        .query_row(
            &format!(
                "SELECT r.workflow_id, r.workflow_node, r.trigger_event_id, p.id, p.key,
                        COALESCE(
                          (SELECT json_extract(e.payload_json, '$.{CARRIED}') FROM event e
                           WHERE e.entity_kind = 'run' AND e.entity_id = r.id
                             AND e.kind = 'run.created'),
                          (SELECT json_extract(e.payload_json, '$.{CARRIED}') FROM event e
                           WHERE e.id = r.trigger_event_id AND NOT EXISTS (
                               SELECT 1 FROM workflow_firing f WHERE f.run_id = r.id)))
                 FROM run r JOIN project p ON p.id = r.project_id
                 WHERE r.id = ?1"
            ),
            [run_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((workflow_id, node, event, project_id, project, carried)) = found else {
        return Ok(None);
    };
    let carried: Option<Vec<Held>> = carried
        .map(|text| serde_json::from_str(&text))
        .transpose()?;
    let own = workflow_id.zip(node);
    if own.is_none() && carried.is_none() {
        return Ok(None);
    }
    // `None` once anything cannot be found.
    let mut held = Some(Vec::new());
    let mut named = None;
    if let Some((workflow_id, node)) = own {
        // A run handed on to another project is still the workflow's.
        let home: Option<String> = conn
            .query_row(
                "SELECT p.key FROM workflow w JOIN project p ON p.id = w.project_id
                 WHERE w.id = ?1",
                [workflow_id],
                |r| r.get(0),
            )
            .optional()?;
        let home = home.unwrap_or(project);
        let (name, now) = node_now(conn, &home, workflow_id, &node)?;
        // A plan check has no firing: it counts as the node is now, as long
        // as that node still is the validator.
        let check: bool = conn.query_row(
            "SELECT workflow_link IS ?2 FROM run WHERE id = ?1",
            rusqlite::params![run_id, crate::workflow_check::CHECK_LINK],
            |r| r.get(0),
        )?;
        let then = if check {
            now.clone().filter(|n| n.validator)
        } else {
            node_when_set_off(conn, workflow_id, run_id, event)?
        };
        named = Some((name, node));
        held = then.zip(now).map(|(then, now)| {
            vec![
                Held::of(workflow_id, &home, then),
                Held::of(workflow_id, &home, now),
            ]
        });
    }
    if let Some(carried) = carried {
        // Empty: the run that wrote the event could do nothing itself.
        if carried.is_empty() {
            held = None;
        }
        for then in carried {
            let (name, now) = node_now(conn, &then.home, then.workflow_id, &then.node)?;
            named.get_or_insert((name, then.node.clone()));
            match (held.as_mut(), now) {
                (Some(held), Some(now)) => {
                    let now = Held::of(then.workflow_id, &then.home, now);
                    // Without this the list would double with every hand-on.
                    for one in [then, now] {
                        if !held.contains(&one) {
                            held.push(one);
                        }
                    }
                }
                _ => held = None,
            }
        }
    }
    let (workflow, node) = named.unwrap_or_default();
    Ok(Some(RunLimits {
        run_id,
        workflow,
        node,
        project_id,
        held: held.unwrap_or_default(),
    }))
}

/// The workflow's name and the node as they are now.
fn node_now(
    conn: &Connection,
    project: &str,
    workflow_id: i64,
    node: &str,
) -> Result<(String, Option<Node>), StoreError> {
    let current = workflows::by_id(conn, project, workflow_id)?;
    let name = current
        .as_ref()
        .map_or_else(String::new, |w| w.definition.name.clone());
    let now = current.and_then(|w| w.definition.nodes.into_iter().find(|n| n.key == node));
    Ok((name, now))
}

fn node_when_set_off(
    conn: &Connection,
    workflow_id: i64,
    run_id: i64,
    event: Option<i64>,
) -> Result<Option<Node>, StoreError> {
    let then: Option<Option<String>> = conn
        .query_row(
            "SELECT json_extract(body_json, '$.node') FROM workflow_firing
             WHERE workflow_id = ?1 AND id = COALESCE(
                 (SELECT id FROM workflow_firing WHERE run_id = ?2),
                 (SELECT firing_id FROM workflow_firing_event
                  WHERE workflow_id = 0 AND link_key IN ('', '>') AND event_id = ?3))",
            params![workflow_id, run_id, event],
            |r| r.get(0),
        )
        .optional()?;
    Ok(then
        .flatten()
        .map(|text| serde_json::from_str(&text))
        .transpose()?)
}

/// Writes down that a call of the run was refused.
pub fn record_refusal(
    tx: &Transaction<'_>,
    now: i64,
    user_id: i64,
    limits: &RunLimits,
    call: &str,
    reason: &str,
) -> Result<(), StoreError> {
    let payload = json!({
        "workflow": limits.workflow, "node": limits.node, "call": call, "reason": reason,
    });
    let told: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM event
                        WHERE entity_kind = 'run' AND entity_id = ?1 AND kind = ?2
                          AND json_extract(payload_json, '$.reason') = ?3)",
        params![limits.run_id, REFUSED_EVENT, reason],
        |r| r.get(0),
    )?;
    if !told {
        emit_as(
            tx,
            now,
            Some(user_id),
            Some(limits.project_id),
            "run",
            limits.run_id,
            REFUSED_EVENT,
            &payload,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_or_card_scope_covers_only_the_cards_that_match() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project (id INTEGER, key TEXT);
             CREATE TABLE issue (id INTEGER, project_id INTEGER, number INTEGER);
             CREATE TABLE issue_label (issue_id INTEGER, label_id INTEGER);
             INSERT INTO project VALUES (1, 'AA');
             INSERT INTO issue VALUES (10, 1, 1), (20, 1, 2);
             INSERT INTO issue_label VALUES (10, 7);",
        )
        .unwrap();
        let node = |scope: serde_json::Value| -> Node {
            serde_json::from_value(json!({"key": "a", "role": "a", "agent": "a", "scope": scope}))
                .unwrap()
        };
        let covers = |node: &Node, project: &str, number| {
            node_covers(&conn, &node.scope, "AA", project, number).unwrap()
        };
        let labelled = node(json!({"labels": [7]}));
        assert!(covers(&labelled, "AA", 1));
        assert!(!covers(&labelled, "AA", 2));
        // Both lists have to be satisfied.
        let both = node(json!({"labels": [7], "cards": [2]}));
        assert!(!covers(&both, "AA", 1) && !covers(&both, "AA", 2));
        // Card numbers are those of the workflow's project only.
        let listed = node(json!({"cards": [1]}));
        assert!(covers(&listed, "AA", 1) && !covers(&listed, "BB", 1));
        let elsewhere = node(json!({"projects": ["BB"]}));
        assert!(!covers(&elsewhere, "AA", 1) && covers(&elsewhere, "BB", 1));
    }
}
