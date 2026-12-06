//! Where the editor draws the nodes of a workflow.
//!
//! Positions are presentation only. They are not part of the definition, so
//! saving them leaves the version, the pauses, the plan's validation and the
//! templates alone. A node without a position is placed by the editor.

use std::collections::BTreeMap;

use rusqlite::{Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::projects::{Rejection, emit_as};
use crate::workflows::{self, Workflow};

/// The entry of the element that stands for "any event of the project"; no node
/// has an empty key.
pub const START: &str = "";

/// The farthest from the origin a position may be.
pub const MAX_COORDINATE: i32 = 100_000;

/// Node key (or [`START`]) to the top left corner of its box.
pub type Layout = BTreeMap<String, [i32; 2]>;

/// Replaces the stored positions. Entries naming no node are dropped. No
/// change writes nothing. As with the definition, an agent may not do it while
/// the workflow is on.
pub fn set_layout(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    name: &str,
    mut layout: Layout,
) -> Result<Workflow, StoreError> {
    let project = workflows::managed(tx, actor, project_key)?;
    let current = workflows::get_workflow(tx, actor, project_key, name)?;
    layout.retain(|key, _| {
        key == START || current.definition.nodes.iter().any(|node| node.key == *key)
    });
    if layout
        .values()
        .flatten()
        .any(|v| v.unsigned_abs() > MAX_COORDINATE.unsigned_abs())
    {
        return Err(Rejection::Invalid(format!(
            "a position must be within {MAX_COORDINATE} of the origin"
        ))
        .into());
    }
    if layout == current.layout {
        return Ok(current);
    }
    if current.enabled && workflows::is_agent(actor) {
        return Err(workflows::person_only("edit a workflow that is on"));
    }
    tx.execute(
        "UPDATE workflow SET layout_json = ?1 WHERE id = ?2",
        params![serde_json::to_string(&layout)?, current.id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "workflow",
        current.id,
        "workflow.arranged",
        &json!({ "name": current.definition.name, "positions": layout.len() }),
    )?;
    workflows::get_workflow(tx, actor, project_key, name)
}
