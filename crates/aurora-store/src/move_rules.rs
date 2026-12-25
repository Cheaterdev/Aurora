//! The `refuse_move` blocks of the workflows that are on: rules asked before a
//! card enters a column, in the transaction that would move or create it.
//!
//! They fail closed. A block that cannot be read, or whose condition cannot be
//! decided, refuses the move. A pause and the hold label of a workflow do not
//! lift them: only turning the workflow off, editing or deleting it does.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::StoreError;
use crate::automations::{self, MoveFacts};
use crate::gates::{Block, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::workflows::{Link, LinkAction};

/// One block that refuses a move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    pub workflow: String,
    pub block: String,
    pub message: String,
}

/// The reasons of `refused` as one text for people.
pub(crate) fn words(refused: &[Refused]) -> String {
    let each: Vec<String> = refused
        .iter()
        .map(|r| {
            format!(
                "workflow \"{}\" (block \"{}\"): {}",
                r.workflow, r.block, r.message
            )
        })
        .collect();
    each.join("; ")
}

/// Every block of the project that refuses the move `facts` describes.
pub(crate) fn refusing(
    conn: &Connection,
    project_id: i64,
    facts: &MoveFacts,
) -> Result<Vec<Refused>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT w.name, l.link_key, l.body_json FROM workflow_link l
         JOIN workflow w ON w.id = l.workflow_id
         WHERE w.project_id = ?1 AND w.enabled = 1
           AND json_extract(l.body_json, '$.action.kind') = 'refuse_move'
         ORDER BY w.id, l.position",
    )?;
    let blocks = stmt
        .query_map([project_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?))
        })?
        .collect::<Result<Vec<(String, String, String)>, _>>()?;
    let mut refused = Vec::new();
    for (workflow, block, body) in blocks {
        let message = match serde_json::from_str::<Link>(&body) {
            Ok(Link {
                on,
                condition,
                action: LinkAction::RefuseMove { message },
                ..
            }) if on == crate::workflows::MOVING => {
                match automations::move_holds(conn, &condition, facts) {
                    Ok(false) => continue,
                    Ok(true) => message,
                    Err(why) => format!("the rule cannot be decided: {why}"),
                }
            }
            _ => "the rule cannot be read".to_string(),
        };
        refused.push(Refused {
            workflow,
            block,
            message,
        });
    }
    Ok(refused)
}

/// The blocks that refuse moving the card `issue_id` into `to_column` as `mover`.
pub(crate) fn refusing_move(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    from_column: i64,
    to_column: i64,
    mover: i64,
) -> Result<Vec<Refused>, StoreError> {
    if from_column == to_column {
        return Ok(Vec::new());
    }
    let card = conn
        .query_row(
            "SELECT title, type_id, assignee_id, priority FROM issue WHERE id = ?1",
            [issue_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((title, type_id, assignee, priority)) = card else {
        return Ok(Vec::new());
    };
    let mut stmt =
        conn.prepare("SELECT label_id FROM issue_label WHERE issue_id = ?1 ORDER BY label_id")?;
    let labels = stmt
        .query_map(params![issue_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    refusing(
        conn,
        project_id,
        &MoveFacts {
            title,
            from_column: Some(from_column),
            to_column,
            type_id,
            assignee,
            priority,
            labels,
            in_open_cycle: crate::cycles::in_open_cycle(conn, issue_id)?,
            mover,
        },
    )
}

pub const MOVE_RULE_GATE: &str = "workflow_move_rule";

pub struct MoveRule;

impl Gate for MoveRule {
    fn name(&self) -> &'static str {
        MOVE_RULE_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::MoveCard
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Move {
            project_id,
            issue_id,
            from_column: Some(from),
            to_column,
            mover,
        } = *subject
        else {
            return Ok(Verdict::Allow);
        };
        let refused = refusing_move(conn, project_id, issue_id, from, to_column, mover.user_id)?;
        Ok(if refused.is_empty() {
            Verdict::Allow
        } else {
            Verdict::Block(Block {
                reason: format!("move refused: {}", words(&refused)),
                owner: Owner::Workflow,
                lasting: Lasting::Permanent,
                lift: Lift::Nobody,
            })
        })
    }
}
