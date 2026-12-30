//! A **thread** is the saved session of one team on one card: the owner team,
//! a reviewer, a tester and every other team that works on the card each keep
//! their own, and a later run of the same team continues it.
//!
//! The session is an ordinary `agent_context` row owned by Aurora, so resume,
//! the "already told" marks and a failed resume work as for any context. The
//! runner calls [`attach`] when a run starts, for programs that can continue a
//! session. A run whose context a person or a rule chose keeps that context.
//!
//! A thread that cannot be continued, because what the team is run with changed,
//! it was made on another machine, or its worker was removed or no longer takes
//! the team's work, is replaced by a new one.
//!
//! A thread without a session yet starts as a fork of the team's base in use
//! (see [`crate::team_base`]) when there is a usable one on the run's machine.
//! A run of it without a working copy starts in the base's folder.
//!
//! No events: like a run's use of a context, this is operational state.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::{agents, contexts, project_contexts, team_base, workers};

const ENGINE_CHANGED: &str = "the team's engine changed";
const OTHER_MACHINE: &str = "the team's thread on this card was made on another machine";

struct Run {
    agent_id: i64,
    issue_id: i64,
    context_id: Option<i64>,
    model: Option<String>,
    effort: Option<String>,
    worker_id: Option<i64>,
    project: String,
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
        "SELECT r.agent_id, r.issue_id, r.context_id, r.context_model, r.context_effort,
                r.worker_id, p.key
         FROM run r JOIN project p ON p.id = r.project_id WHERE r.id = ?1",
        [run_id],
        |row| {
            Ok(Run {
                agent_id: row.get(0)?,
                issue_id: row.get(1)?,
                context_id: row.get(2)?,
                model: row.get(3)?,
                effort: row.get(4)?,
                worker_id: row.get(5)?,
                project: row.get(6)?,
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
        // A run queued with the team's own thread is looked at again, so that
        // one that can no longer be continued is replaced.
        let own: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM card_thread
             WHERE session_id = ?1 AND issue_id = ?2 AND agent_id = ?3)",
            [context, run.issue_id, run.agent_id],
            |row| row.get(0),
        )?;
        if !owned
            || (!own
                && (is_thread(tx, context)?
                    || !project_contexts::launch_matches(tx, context, &agent)?))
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
    let latest_is_none = latest.is_none();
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
            let replaced = match earlier {
                None => None,
                Some(thread) if thread.session_ref.is_none() => thread.replaced,
                Some(thread) if !same_engine(&thread) => Some(ENGINE_CHANGED.to_string()),
                Some(thread) => Some(left_behind(tx, thread.worker_id, &run)?),
            };
            let session = contexts::next_id(tx)?;
            tx.execute(
                "INSERT INTO agent_context (id, agent_id, name, created_by, created, updated,
                     instructions, instructions_by, instructions_approved_version,
                     instructions_approved_by, project_owned)
                 VALUES (?5, ?1, char(1) || ?5, ?2, ?3, ?3, ?4, ?2, 1, ?2, 1)",
                params![agent.id, agent.user_id, now, instructions, session],
            )?;
            // Looked for before this thread exists, so it finds no session of its own.
            let saved = match latest_is_none {
                true => saved_session(tx, run_id, &run, &agent, &overrides)?,
                false => None,
            };
            tx.execute(
                "INSERT INTO card_thread (session_id, issue_id, agent_id, profile, overrides, replaced)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![session, run.issue_id, run.agent_id, profile, overrides, replaced],
            )?;
            if let Some(saved) = saved {
                tx.execute(
                    "UPDATE agent_context SET session_ref = ?2, worker_id = ?3 WHERE id = ?1",
                    params![session, saved.session_ref, run.worker_id],
                )?;
                if saved.worked {
                    note_work(tx, session)?;
                }
            }
            session
        }
    };
    tx.execute(
        "UPDATE run SET context_id = ?1 WHERE id = ?2",
        params![session_id, run_id],
    )?;
    choose_base(tx, session_id, run_id)?;
    Ok(())
}

/// A session from before the team had threads.
struct Saved {
    session_ref: String,
    /// The run it is taken from was no review.
    worked: bool,
}

/// The session of the team's last successful run on the card, when that run
/// used a project context and this run can continue it: same engine, same
/// machine, and no other thread has taken it.
fn saved_session(
    conn: &Connection,
    run_id: i64,
    run: &Run,
    agent: &agents::Agent,
    overrides: &str,
) -> Result<Option<Saved>, StoreError> {
    let found: Option<(i64, i64, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT id, context_id, context_model, context_effort FROM run
             WHERE issue_id = ?1 AND agent_id = ?2 AND id <> ?3 AND status = 'succeeded'
               AND chat_id IS NULL AND context_id IS NOT NULL
             ORDER BY id DESC LIMIT 1",
            [run.issue_id, run.agent_id, run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((earlier, context, model, effort)) = found else {
        return Ok(None);
    };
    let session: Option<String> = conn
        .query_row(
            "SELECT c.session_ref FROM agent_context c
             JOIN project_context_session s ON s.session_id = c.id AND s.agent_id = ?2
             WHERE c.id = ?1 AND c.status = 'active' AND c.worker_id IS ?3
               AND NOT EXISTS (SELECT 1 FROM card_thread t
                               JOIN agent_context o ON o.id = t.session_id
                               WHERE o.session_ref = c.session_ref AND t.agent_id = ?2)",
            params![context, run.agent_id, run.worker_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(session_ref) = session else {
        return Ok(None);
    };
    let theirs = json!([model, effort]).to_string();
    if theirs != overrides || !project_contexts::launch_matches(conn, context, agent)? {
        return Ok(None);
    }
    Ok(Some(Saved {
        session_ref,
        worked: !contexts::is_review(conn, earlier)?,
    }))
}

/// Why a thread made on `worker_id` is not continued by this run.
fn left_behind(conn: &Connection, worker_id: Option<i64>, run: &Run) -> Result<String, StoreError> {
    let Some(id) = worker_id else {
        return Ok(OTHER_MACHINE.to_string());
    };
    let Some(gone) = workers::gone(conn, id, run.agent_id, &run.project)? else {
        return Ok(OTHER_MACHINE.to_string());
    };
    let name = workers::get_worker(conn, id)?.name;
    let made = format!("the worker {name}, which the team's thread on this card was made on,");
    Ok(match gone {
        workers::Gone::Removed => format!("{made} was removed"),
        workers::Gone::NotTaking => {
            format!("{made} no longer takes this team's work in this project")
        }
    })
}

/// Keeps `commit` as the code a run's thread last saw. Not for a run that left
/// the saved session alone.
pub(crate) fn note_seen(tx: &Transaction<'_>, run_id: i64, commit: &str) -> Result<(), StoreError> {
    let context: Option<i64> = tx
        .query_row(
            "SELECT context_id FROM run WHERE id = ?1 AND status = 'succeeded'",
            [run_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(context) = context else {
        return Ok(());
    };
    if commit.is_empty() || contexts::sits_out(tx, context, run_id)? {
        return Ok(());
    }
    tx.execute(
        "UPDATE card_thread SET seen_commit = ?2 WHERE session_id = ?1",
        params![context, commit],
    )?;
    Ok(())
}

/// The commit of the code a thread's session last saw.
pub fn seen_commit(conn: &Connection, context_id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT seen_commit FROM card_thread WHERE session_id = ?1",
            [context_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Picks what a thread without a session starts from: a fork of the base in
/// use, or nothing. A thread with a session, and a context that is no thread,
/// stay as they are.
pub fn choose_base(tx: &Transaction<'_>, context_id: i64, run_id: i64) -> Result<(), StoreError> {
    let found: Option<(i64, i64, Option<i64>)> = tx
        .query_row(
            "SELECT t.agent_id, i.project_id, r.worker_id
             FROM card_thread t
             JOIN agent_context c ON c.id = t.session_id
             JOIN issue i ON i.id = t.issue_id
             JOIN run r ON r.id = ?2
             WHERE t.session_id = ?1 AND c.session_ref IS NULL",
            [context_id, run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((agent_id, project_id, worker_id)) = found else {
        return Ok(());
    };
    let (source, note) = match team_base::fork_source(tx, agent_id, project_id, worker_id)? {
        Some(Ok(source)) => (Some(source), None),
        Some(Err(why)) => (None, Some(why)),
        None => (None, None),
    };
    tx.execute(
        "UPDATE card_thread
         SET folder = ?2, base_session = ?3, base_commit = ?4, base_mark = ?5, base_note = ?6
         WHERE session_id = ?1",
        params![
            context_id,
            source.as_ref().map(|s| &s.folder),
            source.as_ref().map(|s| &s.session),
            source.as_ref().and_then(|s| s.commit.as_ref()),
            source.as_ref().map(|s| &s.mark),
            note
        ],
    )?;
    Ok(())
}

/// A thread a run is about to fork from its base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFork {
    /// The base's session.
    pub session: String,
    /// The commit the base was made at.
    pub commit: Option<String>,
    /// The team's standing text is not the one the base was told.
    pub rules_changed: bool,
}

/// The fork a run of this context starts with: only for a thread that has no
/// session of its own yet.
pub fn pending_fork(conn: &Connection, context_id: i64) -> Result<Option<PendingFork>, StoreError> {
    let found: Option<(String, Option<String>, String, i64, i64)> = conn
        .query_row(
            "SELECT t.base_session, t.base_commit, COALESCE(t.base_mark, ''), t.agent_id,
                    i.project_id
             FROM card_thread t
             JOIN agent_context c ON c.id = t.session_id
             JOIN issue i ON i.id = t.issue_id
             WHERE t.session_id = ?1 AND c.session_ref IS NULL AND t.base_session IS NOT NULL",
            [context_id],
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
    let Some((session, commit, mark, agent_id, project_id)) = found else {
        return Ok(None);
    };
    Ok(Some(PendingFork {
        session,
        commit,
        rules_changed: team_base::standing_mark(conn, agent_id, project_id)? != mark,
    }))
}

/// The name of the base's folder of a forked thread.
pub fn folder(conn: &Connection, context_id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT folder FROM card_thread WHERE session_id = ?1",
            [context_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// The fork did not work: the thread starts without a base, where it was
/// going to run.
pub fn fork_failed(tx: &Transaction<'_>, context_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE card_thread SET base_session = NULL WHERE session_id = ?1",
        [context_id],
    )?;
    Ok(())
}

/// Why a thread without a session does not fork the base there is.
pub(crate) fn base_unused(
    conn: &Connection,
    context_id: i64,
) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT t.base_note FROM card_thread t JOIN agent_context c ON c.id = t.session_id
             WHERE t.session_id = ?1 AND c.session_ref IS NULL",
            [context_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Whether `session` is the base the thread was forked from, which is never
/// kept as the thread's own: resuming it would write to the base.
pub(crate) fn is_base(
    conn: &Connection,
    context_id: i64,
    session: &str,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM card_thread WHERE session_id = ?1 AND base_session = ?2)",
        params![context_id, session],
        |row| row.get(0),
    )?)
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

/// Gives a starting run the first of its build folders that no other active run
/// on the same machine uses. A question's run builds nothing and takes none.
pub fn take_build_slot(tx: &Transaction<'_>, run_id: i64) -> Result<(), StoreError> {
    let mine: Option<i64> = tx
        .query_row(
            "SELECT context_id FROM run
             WHERE id = ?1 AND status = 'starting' AND question_id IS NULL",
            [run_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(mine) = mine else {
        return Ok(());
    };
    let key = build_key(tx, mine)?;
    let others: Vec<(i64, i64)> = tx
        .prepare(
            "SELECT other.context_id, other.build_slot FROM run me
             JOIN run other ON other.id <> me.id AND other.project_id = me.project_id
                 AND other.worker_id IS me.worker_id
             WHERE me.id = ?1 AND other.status IN ('starting', 'running')
               AND other.context_id IS NOT NULL AND other.build_slot IS NOT NULL",
        )?
        .query_map([run_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut taken = Vec::new();
    for (context, slot) in others {
        if build_key(tx, context)? == key {
            taken.push(slot);
        }
    }
    let mut slot = 0;
    while taken.contains(&slot) {
        slot += 1;
    }
    tx.execute(
        "UPDATE run SET build_slot = ?2 WHERE id = ?1",
        [run_id, slot],
    )?;
    Ok(())
}

/// Which of its build folders a run was given.
pub fn build_slot(conn: &Connection, run_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(build_slot, 0) FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?)
}

/// The key of the build folder of a run's context. A team's threads in a project
/// share one, so that a new card does not build everything from nothing; runs at
/// once each use a folder of their own under it (see [`take_build_slot`]).
pub fn build_key(conn: &Connection, context_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE((
             SELECT b.build_key FROM card_thread t
             JOIN issue i ON i.id = t.issue_id
             JOIN thread_build b ON b.agent_id = t.agent_id AND b.project_id = i.project_id
             WHERE t.session_id = ?1), (
             SELECT MIN(other.session_id) FROM card_thread t
             JOIN issue i ON i.id = t.issue_id
             JOIN card_thread other ON other.agent_id = t.agent_id
             JOIN issue j ON j.id = other.issue_id AND j.project_id = i.project_id
             WHERE t.session_id = ?1), ?1)",
        [context_id],
        |row| row.get(0),
    )?)
}
