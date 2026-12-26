//! "Why is this blocked": every block the execution gates hold on a card or a
//! run right now, asked live through [`gates::evaluate`], so the answer is the
//! one the operation itself would get.
//!
//! On a card it asks about:
//! - each queued run of the card (starting it);
//! - each workflow firing of the card that is pending, or stopped at a limit
//!   whose marker is still open (following its link);
//! - when an agent is assigned, that agent moving the card into each other
//!   column. Nothing records refused moves, so this is the only way to see
//!   them; a person's moves are not asked about, because a person sees the
//!   refusal and its reason when they move the card.
//!
//! - integrating the card's change, when an attempt to was blocked.
//!
//! On a run it asks about starting it, when it is queued.
//!
//! Only reads; nothing here is written or recorded.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::StoreError;
use crate::gates::{self, Block, Mover, Operation, Subject};
use crate::projects::not_found;

/// What a block stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum About {
    /// Starting this queued run.
    Run { run_id: i64, agent: String },
    /// A workflow link acting on the card.
    Firing {
        firing_id: i64,
        workflow: String,
        link: String,
    },
    /// The card's agent moving the card into this column.
    Move {
        column_id: i64,
        column: String,
        agent_id: i64,
        agent: String,
    },
    /// Integrating the card's change into this branch.
    Integration { change_id: i64, target: String },
}

/// One block a gate holds now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveBlock {
    pub operation: Operation,
    pub about: About,
    pub gate: &'static str,
    #[serde(flatten)]
    pub block: Block,
}

/// Every active block on a card or a run, in the order they are asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhyBlocked {
    /// The project's key.
    pub project: String,
    /// The card, `KEY-n`.
    pub issue: String,
    /// The run, when the question is about one run.
    pub run_id: Option<i64>,
    pub blocks: Vec<ActiveBlock>,
}

fn add(
    conn: &Connection,
    blocks: &mut Vec<ActiveBlock>,
    operation: Operation,
    subject: Subject,
    about: &About,
) -> Result<(), StoreError> {
    let decision = gates::evaluate(conn, operation, subject)?;
    blocks.extend(decision.blocks.into_iter().map(|b| ActiveBlock {
        operation,
        about: about.clone(),
        gate: b.gate,
        block: b.block,
    }));
    Ok(())
}

/// Starting a queued run.
fn run_blocks(
    conn: &Connection,
    blocks: &mut Vec<ActiveBlock>,
    project_id: i64,
    run_id: i64,
    agent: String,
) -> Result<(), StoreError> {
    add(
        conn,
        blocks,
        Operation::StartRun,
        Subject::Run { project_id, run_id },
        &About::Run { run_id, agent },
    )
}

/// The blocks on the card `key`-`number`. Not found: no such card.
pub fn for_issue(conn: &Connection, key: &str, number: i64) -> Result<WhyBlocked, StoreError> {
    let card: Option<(i64, i64, String, i64, Option<i64>)> = conn
        .query_row(
            "SELECT i.id, p.id, p.key, i.column_id, i.assignee_id
             FROM issue i JOIN project p ON p.id = i.project_id
             WHERE p.key = ?1 AND i.number = ?2",
            params![key, number],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((issue_id, project_id, key, column_id, assignee)) = card else {
        return Err(not_found("issue"));
    };
    let mut blocks = Vec::new();

    let queued: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(
            "SELECT r.id, u.name FROM run r
             JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
             WHERE r.issue_id = ?1 AND r.status = 'queued' ORDER BY r.id",
        )?;
        stmt.query_map([issue_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    for (run_id, agent) in queued {
        run_blocks(conn, &mut blocks, project_id, run_id, agent)?;
    }

    let firings: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, workflow_name, link_key FROM workflow_firing
             WHERE issue_id = ?1 AND (state = 'pending' OR marker = 'open') ORDER BY id",
        )?;
        stmt.query_map([issue_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?
    };
    for (firing_id, workflow, link) in firings {
        add(
            conn,
            &mut blocks,
            Operation::FollowLink,
            Subject::Firing {
                project_id,
                firing_id,
            },
            &About::Firing {
                firing_id,
                workflow,
                link,
            },
        )?;
    }

    let agent: Option<(i64, String)> = match assignee {
        None => None,
        Some(user_id) => conn
            .query_row(
                "SELECT id, name FROM user WHERE id = ?1 AND kind = 'agent'
                     AND id NOT IN (SELECT user_id FROM human_team)",
                [user_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
    };
    if let Some((agent_id, agent)) = agent {
        let columns: Vec<(i64, String)> = {
            let mut stmt = conn.prepare(
                "SELECT id, name FROM \"column\" WHERE project_id = ?1 AND id <> ?2
                 ORDER BY position, id",
            )?;
            stmt.query_map(params![project_id, column_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<_, _>>()?
        };
        for (to, name) in columns {
            add(
                conn,
                &mut blocks,
                Operation::MoveCard,
                Subject::Move {
                    project_id,
                    issue_id,
                    from_column: Some(column_id),
                    to_column: to,
                    mover: Mover {
                        user_id: agent_id,
                        agent: true,
                    },
                },
                &About::Move {
                    column_id: to,
                    column: name,
                    agent_id,
                    agent: agent.clone(),
                },
            )?;
        }
    }

    integration_blocks(conn, &mut blocks, project_id, issue_id)?;

    Ok(WhyBlocked {
        issue: format!("{key}-{number}"),
        project: key,
        run_id: None,
        blocks,
    })
}

/// Integrating the card's change, once an attempt was blocked: asked live, so
/// a block that lifted since is not listed. Not asked before anyone tried, so
/// a project that never integrates shows nothing.
fn integration_blocks(
    conn: &Connection,
    blocks: &mut Vec<ActiveBlock>,
    project_id: i64,
    issue_id: i64,
) -> Result<(), StoreError> {
    let tried: Option<(i64, Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT c.id, p.base_branch,
                    (SELECT v.run_id FROM change_revision v WHERE v.change_id = c.id
                     ORDER BY v.id DESC LIMIT 1)
             FROM change c JOIN project p ON p.id = c.project_id
             WHERE c.issue_id = ?1 AND c.state IN ('open', 'published')
               AND (SELECT json_extract(e.payload_json, '$.outcome') FROM event e
                    WHERE e.entity_kind = 'change' AND e.entity_id = c.id AND e.kind = ?2
                      AND json_extract(e.payload_json, '$.operation') = ?3
                    ORDER BY e.id DESC LIMIT 1) = 'blocked'",
            params![
                issue_id,
                gates::DECIDED_EVENT,
                Operation::Integrate.as_str()
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((change_id, base, run_id)) = tried else {
        return Ok(());
    };
    let target = match run_id {
        Some(run_id) => crate::integration::target_of(conn, base.as_deref(), run_id)?,
        None => base,
    }
    .unwrap_or_else(|| "the base branch".to_string());
    add(
        conn,
        blocks,
        Operation::Integrate,
        Subject::Change {
            project_id,
            change_id,
        },
        &About::Integration { change_id, target },
    )
}

/// The blocks on the run `run_id`. Not found: no such run.
pub fn for_run(conn: &Connection, run_id: i64) -> Result<WhyBlocked, StoreError> {
    let run: Option<(i64, String, i64, String, bool)> = conn
        .query_row(
            "SELECT r.project_id, p.key, i.number, u.name, r.status = 'queued'
             FROM run r JOIN project p ON p.id = r.project_id JOIN issue i ON i.id = r.issue_id
             JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
             WHERE r.id = ?1",
            [run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((project_id, key, number, agent, queued)) = run else {
        return Err(not_found("run"));
    };
    let mut blocks = Vec::new();
    if queued {
        run_blocks(conn, &mut blocks, project_id, run_id, agent)?;
    }
    Ok(WhyBlocked {
        issue: format!("{key}-{number}"),
        project: key,
        run_id: Some(run_id),
        blocks,
    })
}
