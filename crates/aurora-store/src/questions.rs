//! A **question**: a person mentions a team that worked on a card, or replies
//! to what it wrote there, and the team answers from its thread on the card.
//!
//! The run that answers only answers. It has a read-only key and no working
//! copy, is not the card's active run, is held by nothing that holds work, sets
//! off no workflow action, and what it says last is posted by Aurora as a reply
//! in the thread of the question. That reply mentions nobody.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::comments;
use crate::outcome::MAX_QUESTION_CHARS;
use crate::prompt;
use crate::runs::{self, RunStatus};

/// The most of the card's description and of one comment the message repeats.
const MAX_QUOTED_CHARS: usize = 4 * MAX_QUESTION_CHARS;
const THREAD_COMMENTS: i64 = 20;

pub fn is_question(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE id = ?1 AND question_id IS NOT NULL)",
        [run_id],
        |row| row.get(0),
    )?)
}

/// Whether the agent has a run on the card that did some of its work.
pub(crate) fn worked_on(
    conn: &Connection,
    issue_id: i64,
    agent_id: i64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND agent_id = ?2
                        AND question_id IS NULL AND started IS NOT NULL)",
        [issue_id, agent_id],
        |row| row.get(0),
    )?)
}

/// Whether a run of this agent on this card is starting or running. A team's
/// runs on a card share its thread, so they go one at a time.
pub(crate) fn team_busy(
    conn: &Connection,
    issue_id: i64,
    agent_id: i64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND agent_id = ?2
                        AND status IN ('starting', 'running'))",
        [issue_id, agent_id],
        |row| row.get(0),
    )?)
}

/// The agent user a reply without a mention of an agent asks: the last agent
/// that wrote in the thread before it.
pub(crate) fn replied_to(conn: &Connection, comment_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT c.author_id FROM comment r
             JOIN comment c ON c.id = r.parent_id OR c.parent_id = r.parent_id
             JOIN agent a ON a.user_id = c.author_id
             WHERE r.id = ?1 AND c.id < r.id AND c.deleted IS NULL
               AND NOT EXISTS (SELECT 1 FROM comment_mention m
                               JOIN agent ma ON ma.user_id = m.user_id
                               WHERE m.comment_id = r.id)
             ORDER BY c.id DESC LIMIT 1",
            [comment_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn quoted(text: &str) -> String {
    runs::clip(text.trim(), MAX_QUOTED_CHARS)
}

/// The first message of the run that answers the comment.
pub fn message(tx: &Transaction<'_>, comment_id: i64) -> Result<String, StoreError> {
    let (parent, project, number, title, description, project_id): (
        i64,
        String,
        i64,
        String,
        Option<String>,
        i64,
    ) = tx.query_row(
        "SELECT COALESCE(c.parent_id, c.id), p.key, i.number, i.title, i.description, p.id
         FROM comment c JOIN issue i ON i.id = c.issue_id JOIN project p ON p.id = i.project_id
         WHERE c.id = ?1",
        [comment_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    let mut text = format!(
        "You are asked a question about {project}-{number} \"{title}\". Only answer it. Change \
         no file, card or code: this run cannot. What you say last is posted as your answer under \
         the question. Say what you know and why it was decided; say so when you did not do the \
         work or do not remember."
    );
    if let Some(description) = description.filter(|d| !d.trim().is_empty()) {
        text.push_str("\n\n## The card\n");
        text.push_str(&quoted(&description));
    }
    let mut stmt = tx.prepare(
        "SELECT u.name, c.body, c.id FROM comment c JOIN user u ON u.id = c.author_id
         WHERE (c.id = ?1 OR c.parent_id = ?1) AND c.id <= ?2 AND c.deleted IS NULL
         ORDER BY c.id DESC LIMIT ?3",
    )?;
    let mut thread = stmt
        .query_map(params![parent, comment_id, THREAD_COMMENTS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    thread.reverse();
    for (author, body, id) in thread {
        let heading = if id == comment_id {
            "The question, from"
        } else {
            "Before it, from"
        };
        text.push_str(&format!("\n\n## {heading} {author}\n{}", quoted(&body)));
    }
    if let Some(handoffs) = prompt::handoffs_block(tx, project_id, number)? {
        text.push_str("\n\n");
        text.push_str(&handoffs);
    }
    Ok(text)
}

/// Posts the end of a question's run as a reply to the question, in the
/// transaction that finishes the run. A canceled run says nothing.
pub(crate) fn answer(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    status: RunStatus,
    limit_hit: bool,
    said: Option<&str>,
    error: Option<&str>,
) -> Result<(), StoreError> {
    let found: Option<(i64, i64, i64, bool, String)> = tx
        .query_row(
            "SELECT COALESCE(c.parent_id, c.id), r.issue_id, a.user_id, r.context_resumed, p.key
             FROM run r JOIN comment c ON c.id = r.question_id
             JOIN agent a ON a.id = r.agent_id JOIN project p ON p.id = r.project_id
             WHERE r.id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((parent, issue_id, user_id, resumed, project)) = found else {
        return Ok(());
    };
    if status == RunStatus::Canceled && !limit_hit {
        return Ok(());
    }
    let said = said.map(str::trim).filter(|text| !text.is_empty());
    let body = match said {
        Some(said) if status == RunStatus::Succeeded && resumed => said.to_string(),
        Some(said) if status == RunStatus::Succeeded => {
            format!("(Answered without this team's earlier session.)\n\n{said}")
        }
        None if status == RunStatus::Succeeded => {
            format!("[Aurora] Run {run_id} ended without an answer.")
        }
        _ => format!(
            "[Aurora] Run {run_id} could not answer: {}",
            error.unwrap_or("it did not finish")
        ),
    };
    let body = runs::clip(
        &runs::redact_keys(&body.replace('\0', "")),
        comments::MAX_BODY_CHARS,
    );
    let actor = Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    comments::add_answer(tx, now, &actor, &project, issue_id, parent, &body, run_id)
}
