//! What may be trimmed to keep the database from growing without bound, and
//! the record that it was.
//!
//! **Events** are the audit trail and the input of the state replay, so almost
//! none may go: a deletion would make `events.state_agreement` fail or erase
//! who changed what. Only the kinds in [`PRUNABLE_KINDS`] (backup reports) and
//! the `run.started` event of a *finished* run (the run row holds the start
//! time and the finish event says how it ended) are ever removed, and only
//! when older than the given age and already acknowledged by every consumer, so
//! no consumer misses one. The newest event is never removed, so the newest id
//! stays what the counter and every cursor say it is. Issue, comment, document, link, user, key and run
//! creation/finish events are kept forever.
//!
//! The delete trigger of the log is lifted only inside [`prune_events`], by a
//! row in `retention_gate` that lives for the length of its transaction (a
//! crash rolls it back with the rest), and each pass writes an `event_pruned`
//! row. `events.ids` then expects exactly that many missing ids: a lost event
//! is still noticed.
//!
//! **Transcripts** are files, so the deleting is the runner crate's job; this
//! module only lists what is old ([`transcript_candidates`]) and records that
//! a file was removed ([`mark_transcript_removed`]) *before* the file is
//! deleted, so a crash between the two leaves a file the next pass sweeps.

use rusqlite::{Connection, Transaction, params};

use crate::StoreError;

/// Event kinds that carry no state and no audit value beyond their age.
pub const PRUNABLE_KINDS: &[&str] = &[
    "backup.failed",
    "backup.drill_passed",
    "backup.drill_failed",
];

/// Most events one call deletes, so a first pass over a large log is several
/// short writes rather than one long one.
pub const PRUNE_BATCH: usize = 5000;

/// A finished run whose transcript file is still on disk (as far as the
/// database knows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptEntry {
    pub run_id: i64,
    /// Unix milliseconds the run ended.
    pub finished: i64,
    /// The size recorded when the run ended; 0 when it was not recorded.
    pub recorded_bytes: i64,
}

/// Deletes up to `batch` prunable events older than `older_than_ms` (as of
/// `now`) that every consumer has acknowledged. Returns how many.
pub fn prune_events(
    tx: &Transaction<'_>,
    now: i64,
    older_than_ms: i64,
    batch: usize,
) -> Result<usize, StoreError> {
    let cutoff = now.saturating_sub(older_than_ms);
    let kinds = PRUNABLE_KINDS
        .iter()
        .map(|k| format!("'{k}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let selection = format!(
        "SELECT e.id FROM event e
         WHERE e.time < ?1
           AND e.id < (SELECT MAX(id) FROM event)
           AND e.id <= COALESCE((SELECT MIN(last_event_id) FROM consumer_cursor), {max})
           AND (e.kind IN ({kinds})
                OR (e.kind = 'run.started' AND EXISTS (
                      SELECT 1 FROM run r WHERE r.id = e.entity_id
                        AND r.status NOT IN ('queued', 'starting', 'running'))))
         ORDER BY e.id LIMIT ?2",
        max = i64::MAX
    );
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(&selection)?;
        let rows = stmt.query_map(params![cutoff, batch as i64], |r| r.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
        return Ok(0);
    };
    tx.execute("INSERT INTO retention_gate (one) VALUES (1)", [])?;
    let mut delete = tx.prepare("DELETE FROM event WHERE id = ?1")?;
    for id in &ids {
        delete.execute([id])?;
    }
    drop(delete);
    tx.execute("DELETE FROM retention_gate", [])?;
    tx.execute(
        "INSERT INTO event_pruned (at, count, first_id, last_id) VALUES (?1, ?2, ?3, ?4)",
        params![now, ids.len() as i64, first, last],
    )?;
    Ok(ids.len())
}

/// How many events were ever pruned (the sum of the records).
pub fn pruned_total(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(count), 0) FROM event_pruned",
        [],
        |r| r.get(0),
    )?)
}

/// Finished runs whose transcript has not been marked removed, oldest first.
pub fn transcript_candidates(conn: &Connection) -> Result<Vec<TranscriptEntry>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, finished, transcript_bytes FROM run
         WHERE transcript_removed IS NULL AND finished IS NOT NULL
           AND status NOT IN ('queued', 'starting', 'running')
         ORDER BY finished, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TranscriptEntry {
            run_id: r.get(0)?,
            finished: r.get(1)?,
            recorded_bytes: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Runs whose transcript was marked removed (for sweeping files a crash left).
pub fn removed_transcripts(conn: &Connection) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare("SELECT id FROM run WHERE transcript_removed IS NOT NULL")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Records that the run's transcript file is (about to be) deleted. Only a
/// finished run qualifies; returns whether a row was marked.
pub fn mark_transcript_removed(
    tx: &Transaction<'_>,
    run_id: i64,
    now: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "UPDATE run SET transcript_removed = ?2
         WHERE id = ?1 AND transcript_removed IS NULL AND finished IS NOT NULL
           AND status NOT IN ('queued', 'starting', 'running')",
        params![run_id, now],
    )?;
    Ok(changed == 1)
}
