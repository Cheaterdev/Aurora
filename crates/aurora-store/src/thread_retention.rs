//! Removing the threads (see [`crate::threads`]) of cards that have been closed
//! for longer than a server setting says. Unset, they are kept for ever.
//!
//! A card is closed in a column of state `completed` or `canceled`. The time
//! counts from its last move to another column or its last finished run,
//! whichever is later, and a card with a run waiting or going keeps its threads.
//!
//! No events, like the threads themselves. The server's files are the caller's
//! job; workers hear of theirs through [`crate::worker_folders`].

use rusqlite::{Connection, Transaction, params};

use crate::auth::Principal;
use crate::{StoreError, settings, threads, worker_folders};

/// The server setting: how many days a closed card's threads are kept.
pub const KEEP_DAYS_SETTING: &str = "thread_keep_days";
pub const MAX_KEEP_DAYS: u32 = 3650;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// `None` keeps them for ever.
pub fn keep_days(conn: &Connection) -> Result<Option<u32>, StoreError> {
    Ok(settings::get(conn, KEEP_DAYS_SETTING)?.and_then(|value| value.parse().ok()))
}

/// Saves how long they are kept; `None` for ever. Only an owner may.
pub fn set_keep_days(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    days: Option<&str>,
) -> Result<(), StoreError> {
    settings::set(tx, now, actor, KEEP_DAYS_SETTING, days)?;
    Ok(())
}

/// The threads whose time is up.
pub fn expired(conn: &Connection, now: i64) -> Result<Vec<i64>, StoreError> {
    select(conn, now, None)
}

fn select(conn: &Connection, now: i64, only: Option<i64>) -> Result<Vec<i64>, StoreError> {
    let Some(days) = keep_days(conn)? else {
        return Ok(Vec::new());
    };
    let cutoff = now.saturating_sub(i64::from(days) * DAY_MS);
    let found = conn
        .prepare(
            "SELECT t.session_id FROM card_thread t
             JOIN issue i ON i.id = t.issue_id
             JOIN \"column\" col ON col.id = i.column_id
             WHERE col.state_type IN ('completed', 'canceled')
               AND (?2 IS NULL OR t.session_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id
                               AND r.status IN ('queued', 'starting', 'running'))
               AND MAX(
                   i.created,
                   COALESCE((SELECT MAX(e.time) FROM event e
                             WHERE e.entity_kind = 'issue' AND e.entity_id = i.id
                               AND e.kind = 'issue.moved'
                               AND json_extract(e.payload_json, '$.from.column_id')
                                   IS NOT json_extract(e.payload_json, '$.to.column_id')), 0),
                   COALESCE((SELECT MAX(r.finished) FROM run r WHERE r.issue_id = i.id), 0)
               ) < ?1
             ORDER BY t.session_id",
        )?
        .query_map(params![cutoff, only], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(found)
}

/// Removes one thread's saved session if its time is still up. Its runs keep
/// their history without it.
pub fn remove(tx: &Transaction<'_>, now: i64, session_id: i64) -> Result<bool, StoreError> {
    if select(tx, now, Some(session_id))?.is_empty() {
        return Ok(false);
    }
    let build_key = threads::build_key(tx, session_id)?;
    tx.execute(
        "INSERT OR IGNORE INTO thread_build (agent_id, project_id, build_key)
         SELECT t.agent_id, i.project_id, ?2 FROM card_thread t
         JOIN issue i ON i.id = t.issue_id WHERE t.session_id = ?1",
        [session_id, build_key],
    )?;
    worker_folders::note(tx, session_id)?;
    tx.execute(
        "UPDATE run SET context_id = NULL WHERE context_id = ?1",
        [session_id],
    )?;
    tx.execute("DELETE FROM agent_context WHERE id = ?1", [session_id])?;
    Ok(true)
}
