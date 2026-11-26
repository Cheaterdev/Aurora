//! What a workflow node limits: the key of a run the node started may do only
//! what the node's rights and scope allow, on top of what the agent itself may
//! do. Nothing here ever grants anything.
//!
//! The node counts as it was when the run was set off **and** as it is now, so
//! an edit during a run can take a right away but never add one. When either
//! cannot be found (the workflow or node was deleted), the run may do nothing.
//!
//! A refused call is recorded as `run.access_refused` on the run, once per run
//! and reason, so a retrying agent does not fill the log.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::auth::sha256_hex;
use crate::projects::emit_as;
use crate::workflows::{self, Node};

pub const REFUSED_EVENT: &str = "run.access_refused";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLimits {
    pub run_id: i64,
    pub workflow: String,
    pub node: String,
    /// The workflow's project: the card numbers of a scope are its.
    pub project: String,
    project_id: i64,
    /// The node then and now; `None` allows nothing.
    nodes: Option<Box<(Node, Node)>>,
}

impl RunLimits {
    pub fn has(&self, right: &str) -> bool {
        let holds = |node: &Node| node.rights.iter().any(|r| r == right);
        self.nodes
            .as_deref()
            .is_some_and(|(then, now)| holds(then) && holds(now))
    }

    /// The agent's own projects that the node's scope leaves.
    pub fn narrow_projects(&self, own: &[String]) -> Vec<String> {
        let Some((then, now)) = self.nodes.as_deref() else {
            return Vec::new();
        };
        own.iter()
            .filter(|key| in_projects(then, key) && in_projects(now, key))
            .cloned()
            .collect()
    }

    /// Whether the scope names cards or labels, so that only single cards in
    /// it can be shown.
    pub fn narrows_cards(&self) -> bool {
        self.nodes.as_deref().is_none_or(|(then, now)| {
            [then, now]
                .iter()
                .any(|n| !n.scope.cards.is_empty() || !n.scope.labels.is_empty())
        })
    }

    pub fn covers_card(
        &self,
        conn: &Connection,
        project: &str,
        number: i64,
    ) -> Result<bool, StoreError> {
        let Some((then, now)) = self.nodes.as_deref() else {
            return Ok(false);
        };
        Ok(node_covers(conn, then, &self.project, project, number)?
            && node_covers(conn, now, &self.project, project, number)?)
    }
}

fn in_projects(node: &Node, key: &str) -> bool {
    node.scope.projects.is_empty() || node.scope.projects.iter().any(|p| p == key)
}

/// Whether a card is in a node's scope. `home` is the workflow's project.
pub(crate) fn node_covers(
    conn: &Connection,
    node: &Node,
    home: &str,
    project: &str,
    number: i64,
) -> Result<bool, StoreError> {
    let scope = &node.scope;
    if !in_projects(node, project) {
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

/// The limits of the run an API key was made for; `None` for every other key.
pub fn for_key(conn: &Connection, key: &str) -> Result<Option<RunLimits>, StoreError> {
    type Found = (i64, i64, String, Option<i64>, i64, String);
    let found: Option<Found> = conn
        .query_row(
            "SELECT r.id, r.workflow_id, r.workflow_node, r.trigger_event_id, p.id, p.key
             FROM api_key k JOIN run r ON r.key_id = k.id JOIN project p ON p.id = r.project_id
             WHERE k.key_hash = ?1 AND r.workflow_id IS NOT NULL",
            [sha256_hex(key)],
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
    let Some((run_id, workflow_id, node, event, project_id, project)) = found else {
        return Ok(None);
    };
    let then: Option<Option<String>> = conn
        .query_row(
            "SELECT json_extract(body_json, '$.node') FROM workflow_firing
             WHERE workflow_id = ?1 AND id = COALESCE(
                 (SELECT id FROM workflow_firing WHERE run_id = ?2),
                 (SELECT firing_id FROM workflow_firing_event
                  WHERE workflow_id = 0 AND link_key = '' AND event_id = ?3))",
            params![workflow_id, run_id, event],
            |r| r.get(0),
        )
        .optional()?;
    let then: Option<Node> = then
        .flatten()
        .map(|text| serde_json::from_str(&text))
        .transpose()?;
    let current = workflows::by_id(conn, &project, workflow_id)?;
    let workflow = current
        .as_ref()
        .map_or_else(String::new, |w| w.definition.name.clone());
    let now = current.and_then(|w| w.definition.nodes.into_iter().find(|n| n.key == node));
    Ok(Some(RunLimits {
        run_id,
        workflow,
        node,
        project,
        project_id,
        nodes: then.zip(now).map(Box::new),
    }))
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
            node_covers(&conn, node, "AA", project, number).unwrap()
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
