//! The thread folders (`contexts/<id>`) that workers still have to remove. A
//! removed thread leaves one row for each worker it ran on; every poll of that
//! worker names it until the worker says the folder is gone, so one that was
//! offline hears of it when it is back.
//!
//! No events, like the threads themselves.

use rusqlite::{Connection, Transaction, params};

use crate::StoreError;

/// The most folders one poll names.
const BATCH: usize = 100;

/// Notes the workers a thread ran on. Call before its runs let go of it.
pub(crate) fn note(tx: &Transaction<'_>, context_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR IGNORE INTO worker_gone_folder (worker_id, context_id)
         SELECT worker_id, ?1 FROM run WHERE context_id = ?1 AND worker_id IS NOT NULL
         UNION SELECT worker_id, ?1 FROM agent_context WHERE id = ?1 AND worker_id IS NOT NULL",
        [context_id],
    )?;
    Ok(())
}

/// The worker removed these.
pub fn removed(
    tx: &Transaction<'_>,
    worker_id: i64,
    context_ids: &[i64],
) -> Result<(), StoreError> {
    let mut delete =
        tx.prepare("DELETE FROM worker_gone_folder WHERE worker_id = ?1 AND context_id = ?2")?;
    for id in context_ids {
        delete.execute(params![worker_id, id])?;
    }
    Ok(())
}

/// The folders to tell the worker about. `kept` are those it already knows of
/// and could not remove yet: naming them again would only wake its poll.
pub fn pending(conn: &Connection, worker_id: i64, kept: &[i64]) -> Result<Vec<i64>, StoreError> {
    let mut statement = conn.prepare(
        "SELECT context_id FROM worker_gone_folder WHERE worker_id = ?1 ORDER BY context_id",
    )?;
    let mut found = Vec::new();
    for id in statement.query_map([worker_id], |row| row.get::<_, i64>(0))? {
        let id = id?;
        if !kept.contains(&id) {
            found.push(id);
            if found.len() == BATCH {
                break;
            }
        }
    }
    Ok(found)
}
