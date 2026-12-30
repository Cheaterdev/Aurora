//! The upgrade which makes every automation rule a workflow. The rules stay in
//! their table, switched off; the workflows act from then on, and are read and
//! written as rules through [`super::rule_view`].

use super::*;
use crate::automations;
use crate::events::{self, Start};
use crate::workflow_engine;

fn cursor(conn: &Connection, name: &str) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT last_event_id FROM consumer_cursor WHERE name = ?1",
            [name],
            |r| r.get(0),
        )
        .optional()?)
}

fn drop_rule_cursor(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM consumer_cursor WHERE name = ?1",
        [automations::CONSUMER],
    )?;
    Ok(())
}

/// Runs inside the migration's transaction.
pub(crate) fn run(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let rules: Vec<(i64, String)> = {
        let mut stmt = tx.prepare(
            "SELECT a.id, p.key FROM automation a JOIN project p ON p.id = a.project_id
             ORDER BY a.id",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    if rules.is_empty() {
        return drop_rule_cursor(tx);
    }
    let now = crate::now_millis();
    // Without a cursor no server ever served the rules, and one starting now
    // would have begun at the newest event.
    let handled = match cursor(tx, automations::CONSUMER)? {
        Some(at) => at,
        None => events::latest_event_id(tx)?,
    };
    let mut live = false;
    for (rule_id, key) in rules {
        let project = get_project(tx, &key)?;
        let workflow = super::convert_rule(tx, now, &key, rule_id)?;
        tx.execute(
            "UPDATE workflow SET since_event = MAX(since_event, ?1) WHERE id = ?2",
            params![handled, workflow.id],
        )?;
        if !workflow.enabled {
            continue;
        }
        let problems = problems_now(tx, &workflow)?;
        if problems.is_empty() {
            live = true;
        } else {
            switch_off(tx, now, &project, workflow.id, &problems)?;
        }
        // Only one of the two may act.
        tx.execute("UPDATE automation SET enabled = 0 WHERE id = ?1", [rule_id])?;
        let name: String = tx.query_row(
            "SELECT name FROM automation WHERE id = ?1",
            [rule_id],
            |r| r.get(0),
        )?;
        emit_as(
            tx,
            now,
            None,
            Some(project.id),
            "automation",
            rule_id,
            "automation.disabled",
            &json!({ "name": name }),
        )?;
    }
    let (engine, _) = events::register_consumer(tx, now, workflow_engine::CONSUMER, Start::Latest)?;
    // An engine which is behind reads those events anyway.
    if live && engine.last_event_id > handled {
        tx.execute(
            "INSERT INTO rule_handover (id, through_event) VALUES (1, ?1)",
            [engine.last_event_id],
        )?;
        Ok(())
    } else {
        drop_rule_cursor(tx)
    }
}

/// A rule which could not act as things stand is not left looking as if it did.
pub(super) fn switch_off(
    tx: &Transaction<'_>,
    now: i64,
    project: &Project,
    id: i64,
    problems: &[Problem],
) -> Result<(), StoreError> {
    let why: Vec<String> = problems
        .iter()
        .map(|p| format!("{}: {}", p.path, p.message))
        .collect();
    let reason = format!(
        "Switched off by an upgrade. This rule could not act: {}. Fix it, then turn it on again.",
        why.join("; ")
    );
    tx.execute(
        "UPDATE workflow SET enabled = 0, off_reason = ?1 WHERE id = ?2",
        params![reason, id],
    )?;
    let mut said = payload(&load(tx, project, id)?);
    said["reason"] = json!(reason);
    emit_as(
        tx,
        now,
        None,
        Some(project.id),
        "workflow",
        id,
        "workflow.disabled",
        &said,
    )
}
