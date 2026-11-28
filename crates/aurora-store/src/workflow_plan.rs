//! The plan a workflow works through, the cards carrying its plan label and the
//! planning document, and the plan version: a hash over what the plan is made
//! of. It is worked out from the database, so no change can be missed.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::StoreError;
use crate::workflows::Definition;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// Equal for two readings exactly when nothing the plan is made of differs.
    pub version: String,
    /// `KEY-n` of its cards, oldest first.
    pub cards: Vec<String>,
    /// The version last accepted as sound; it may be an older one than `version`.
    pub validated: Option<Validated>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Validated {
    pub version: String,
    /// The name of the user who accepted it.
    pub by: Option<String>,
    pub by_id: i64,
    pub at: i64,
}

/// The last line a validator ends with when the plan is sound.
pub const OK_LINE: &str = "PLAN_OK";
/// The start of the last line that says why the plan needs replanning.
pub const REPLAN_MARKER: &str = "NEEDS_REPLAN:";

/// What a validator's run said about the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanVerdict {
    Ok,
    NeedsReplan(String),
}

impl PlanVerdict {
    /// The verdict in the final line of an agent's answer.
    pub fn in_line(line: &str) -> Option<PlanVerdict> {
        let line = line.trim();
        if line == OK_LINE {
            return Some(PlanVerdict::Ok);
        }
        let reasons = line.strip_prefix(REPLAN_MARKER)?.trim();
        (!reasons.is_empty()).then(|| PlanVerdict::NeedsReplan(reasons.to_string()))
    }

    /// The member `plan_verdict` of a run's outcome detail: `ok` or
    /// `needs_replan` with `plan_reasons`.
    pub(crate) fn from_detail(detail: &Value) -> Option<PlanVerdict> {
        match detail["plan_verdict"].as_str()? {
            "ok" => Some(PlanVerdict::Ok),
            "needs_replan" => Some(PlanVerdict::NeedsReplan(
                detail["plan_reasons"].as_str()?.to_string(),
            )),
            _ => None,
        }
    }
}

/// What a write made for a workflow's own work found before it: the validated
/// plan was the current one, or the one being checked was.
pub(crate) struct Own {
    workflow: crate::workflows::Workflow,
    project_id: i64,
    version: String,
}

/// Call before writing for `workflow_id`'s own work, then [`keep`] after it.
pub(crate) fn before_own_write(
    conn: &Connection,
    workflow_id: i64,
) -> Result<Option<Own>, StoreError> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT w.project_id, p.key FROM workflow w JOIN project p ON p.id = w.project_id
             WHERE w.id = ?1
               AND (w.validated_plan IS NOT NULL OR w.validating_plan IS NOT NULL)",
            [workflow_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((project_id, key)) = found else {
        return Ok(None);
    };
    let Some(workflow) = crate::workflows::by_id(conn, &key, workflow_id)? else {
        return Ok(None);
    };
    let plan = read(conn, project_id, &workflow.definition)?;
    Ok(plan.map(|plan| Own {
        workflow,
        project_id,
        version: plan.version,
    }))
}

/// What a workflow changes by its own work asks for no new check: a validated
/// (or being checked) version that was current follows the plan.
pub(crate) fn keep(conn: &Connection, own: &Own) -> Result<(), StoreError> {
    let Some(plan) = read(conn, own.project_id, &own.workflow.definition)? else {
        return Ok(());
    };
    if plan.version != own.version {
        for column in ["validated_plan", "validating_plan"] {
            conn.execute(
                &format!("UPDATE workflow SET {column} = ?1 WHERE id = ?2 AND {column} = ?3"),
                params![plan.version, own.workflow.id, own.version],
            )?;
        }
    }
    Ok(())
}

pub fn validated(conn: &Connection, workflow_id: i64) -> Result<Option<Validated>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT w.validated_plan, u.name, w.validated_by, w.validated_at
             FROM workflow w LEFT JOIN user u ON u.id = w.validated_by
             WHERE w.id = ?1 AND w.validated_plan IS NOT NULL",
            [workflow_id],
            |r| {
                Ok(Validated {
                    version: r.get(0)?,
                    by: r.get(1)?,
                    by_id: r.get(2)?,
                    at: r.get(3)?,
                })
            },
        )
        .optional()?)
}

/// The plan `definition` names in project `project_id` as it is now; `None`
/// without a plan label or a planning document. `validated` is left empty.
pub fn read(
    conn: &Connection,
    project_id: i64,
    definition: &Definition,
) -> Result<Option<Plan>, StoreError> {
    let (Some(label), Some(document)) = (definition.plan_label, definition.plan_document) else {
        return Ok(None);
    };
    let planning = conn
        .query_row(
            "SELECT title, body, archived FROM document WHERE id = ?1 AND project_id = ?2",
            [document, project_id],
            |r| {
                Ok(json!([
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?
                ]))
            },
        )
        .optional()?;

    let mut stmt = conn.prepare(
        "SELECT i.id, p.key || '-' || i.number, i.title, i.description, c.state_type
         FROM issue_label l
         JOIN issue i ON i.id = l.issue_id
         JOIN project p ON p.id = i.project_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE l.label_id = ?1 AND i.project_id = ?2 AND i.archived = 0
         ORDER BY i.id",
    )?;
    let mut rows = stmt.query([label, project_id])?;
    let mut keys = Vec::new();
    let mut cards: Vec<Value> = Vec::new();
    while let Some(row) = rows.next()? {
        keys.push(row.get(1)?);
        cards.push(json!([
            row.get::<_, i64>(0)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ]));
    }

    // A blocker outside the plan counts too: closing it changes what can start.
    let mut stmt = conn.prepare(
        "WITH planned(id) AS (
             SELECT i.id FROM issue_label l JOIN issue i ON i.id = l.issue_id
             WHERE l.label_id = ?1 AND i.project_id = ?2 AND i.archived = 0
         )
         SELECT k.from_issue_id, a.state_type, f.archived,
                k.to_issue_id, b.state_type, t.archived
         FROM issue_link k
         JOIN issue f ON f.id = k.from_issue_id
         JOIN \"column\" a ON a.id = f.column_id
         JOIN issue t ON t.id = k.to_issue_id
         JOIN \"column\" b ON b.id = t.column_id
         WHERE k.kind = 'blocks'
           AND (k.from_issue_id IN planned OR k.to_issue_id IN planned)
         ORDER BY k.from_issue_id, k.to_issue_id",
    )?;
    let links: Vec<Value> = stmt
        .query_map(params![label, project_id], |r| {
            Ok(json!([
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
            ]))
        })?
        .collect::<Result<_, _>>()?;

    // Naming another label or document is a change even if both look alike.
    let whole = json!([label, document, planning, cards, links]);
    let version = Sha256::digest(serde_json::to_vec(&whole)?)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(Some(Plan {
        version,
        cards: keys,
        validated: None,
    }))
}
