//! A **thread** is the saved session of one team on one card: the owner team,
//! a reviewer, a tester and every other team that works on the card each keep
//! their own, and a later run of the same team continues it.
//!
//! The session is an ordinary `agent_context` row owned by Aurora, so resume,
//! the "already told" marks and a failed resume work as for any context. The
//! runner calls [`attach`] when a run starts, for programs that can continue a
//! session. A run whose context a person or a rule chose keeps that context.
//!
//! A thread that cannot be continued, because what the team is run with changed
//! or it was made on another machine, is replaced by a new one.
//!
//! No events: like a run's use of a context, this is operational state.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::{agents, project_contexts};

const ENGINE_CHANGED: &str = "the team's engine changed";
const OTHER_MACHINE: &str = "the team's thread on this card was made on another machine";

struct Run {
    agent_id: i64,
    issue_id: i64,
    context_id: Option<i64>,
    model: Option<String>,
    effort: Option<String>,
    worker_id: Option<i64>,
}

struct Thread {
    session_id: i64,
    profile: String,
    overrides: String,
    replaced: Option<String>,
    session_ref: Option<String>,
    worker_id: Option<i64>,
}

/// Points a starting run at its team's thread on its card, making one when the
/// team has none it can continue. Does nothing for a run whose context was
/// chosen for it (one that is not Aurora's own), and for one whose agent
/// changed since it was queued (that run is refused when it starts).
pub fn attach(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<(), StoreError> {
    let run = tx.query_row(
        "SELECT agent_id, issue_id, context_id, context_model, context_effort, worker_id
         FROM run WHERE id = ?1",
        [run_id],
        |row| {
            Ok(Run {
                agent_id: row.get(0)?,
                issue_id: row.get(1)?,
                context_id: row.get(2)?,
                model: row.get(3)?,
                effort: row.get(4)?,
                worker_id: row.get(5)?,
            })
        },
    )?;
    let agent = agents::agent_config(tx, run.agent_id)?;
    // The area's instructions, as the session chosen at the start carries them.
    let mut instructions = String::new();
    if let Some(context) = run.context_id {
        let (owned, text): (bool, String) = tx.query_row(
            "SELECT project_owned, instructions FROM agent_context WHERE id = ?1",
            [context],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if !owned
            || is_thread(tx, context)?
            || !project_contexts::launch_matches(tx, context, &agent)?
        {
            return Ok(());
        }
        instructions = text;
    }
    let profile = project_contexts::launch_profile(&agent);
    let overrides = json!([run.model, run.effort]).to_string();
    let latest = tx
        .query_row(
            "SELECT t.session_id, t.profile, t.overrides, t.replaced, c.session_ref, c.worker_id
             FROM card_thread t JOIN agent_context c ON c.id = t.session_id
             WHERE t.issue_id = ?1 AND t.agent_id = ?2
             ORDER BY t.session_id DESC LIMIT 1",
            [run.issue_id, run.agent_id],
            |row| {
                Ok(Thread {
                    session_id: row.get(0)?,
                    profile: row.get(1)?,
                    overrides: row.get(2)?,
                    replaced: row.get(3)?,
                    session_ref: row.get(4)?,
                    worker_id: row.get(5)?,
                })
            },
        )
        .optional()?;
    let same_engine = |t: &Thread| t.profile == profile && t.overrides == overrides;
    let here = |t: &Thread| t.session_ref.is_none() || t.worker_id == run.worker_id;
    let session_id = match latest {
        Some(thread) if same_engine(&thread) && here(&thread) => {
            tx.execute(
                "UPDATE agent_context SET
                     instructions_version = instructions_version + 1,
                     instructions_approved_version = instructions_version + 1,
                     instructions = ?1, updated = ?2
                 WHERE id = ?3 AND instructions <> ?1",
                params![instructions, now, thread.session_id],
            )?;
            thread.session_id
        }
        earlier => {
            // A thread that never held a session passes its reason on.
            let replaced = earlier.and_then(|thread| match thread.session_ref {
                None => thread.replaced,
                Some(_) if same_engine(&thread) => Some(OTHER_MACHINE.to_string()),
                Some(_) => Some(ENGINE_CHANGED.to_string()),
            });
            tx.execute(
                "INSERT INTO agent_context (agent_id, name, created_by, created, updated,
                     instructions, instructions_by, instructions_approved_version,
                     instructions_approved_by, project_owned)
                 VALUES (?1, char(1) || (SELECT COALESCE(MAX(id), 0) + 1 FROM agent_context),
                         ?2, ?3, ?3, ?4, ?2, 1, ?2, 1)",
                params![agent.id, agent.user_id, now, instructions],
            )?;
            let session = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO card_thread (session_id, issue_id, agent_id, profile, overrides, replaced)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![session, run.issue_id, run.agent_id, profile, overrides, replaced],
            )?;
            session
        }
    };
    tx.execute(
        "UPDATE run SET context_id = ?1 WHERE id = ?2",
        params![session_id, run_id],
    )?;
    Ok(())
}

pub fn is_thread(conn: &Connection, context_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM card_thread WHERE session_id = ?1)",
        [context_id],
        |row| row.get(0),
    )?)
}

/// Why a thread that has no session yet took the place of an earlier one.
pub(crate) fn replaced(conn: &Connection, context_id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT t.replaced FROM card_thread t JOIN agent_context c ON c.id = t.session_id
             WHERE t.session_id = ?1 AND c.session_ref IS NULL",
            [context_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Whether a run that did the card's work used this thread. `None` for a
/// context that is no thread.
pub(crate) fn worked(conn: &Connection, context_id: i64) -> Result<Option<bool>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT worked FROM card_thread WHERE session_id = ?1",
            [context_id],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn note_work(tx: &Transaction<'_>, context_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE card_thread SET worked = 1 WHERE session_id = ?1 AND worked = 0",
        [context_id],
    )?;
    Ok(())
}

/// The key of the build folder of a run's context. A team's threads in a project
/// share one, so that a new card does not build everything from nothing.
pub fn build_key(conn: &Connection, context_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE((
             SELECT MIN(other.session_id) FROM card_thread t
             JOIN issue i ON i.id = t.issue_id
             JOIN card_thread other ON other.agent_id = t.agent_id
             JOIN issue j ON j.id = other.issue_id AND j.project_id = i.project_id
             WHERE t.session_id = ?1), ?1)",
        [context_id],
        |row| row.get(0),
    )?)
}
