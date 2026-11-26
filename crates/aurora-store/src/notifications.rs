//! What a person is told about without asking: a run that ended `needs_person`
//! or `limit_reached`. One row per person and run, so repeating the write adds
//! nothing. There are no per-project memberships, so the people who can act are
//! every enabled owner and member; the issue's assignee comes first.

use rusqlite::{Connection, Transaction, params};
use serde::Serialize;

use crate::StoreError;
use crate::outcome::RunOutcome;

pub const MAX_LISTED: i64 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notification {
    pub id: i64,
    pub run_id: i64,
    /// `KEY-n`.
    pub issue: String,
    pub outcome: RunOutcome,
    pub reason: Option<String>,
    pub created: i64,
    pub read_at: Option<i64>,
}

pub(crate) fn add_for_run(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    outcome: RunOutcome,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR IGNORE INTO notification (user_id, run_id, kind, created)
         SELECT u.id, r.id, ?2, ?3
         FROM run r JOIN issue i ON i.id = r.issue_id
         JOIN user u ON u.role IN ('owner', 'member') AND u.disabled = 0
         WHERE r.id = ?1
         ORDER BY u.id IS i.assignee_id DESC, u.id",
        params![run_id, outcome, now],
    )?;
    Ok(())
}

/// The person's notifications, newest first.
pub fn list(conn: &Connection, user_id: i64) -> Result<Vec<Notification>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT n.id, n.run_id, p.key || '-' || i.number, n.kind, r.outcome_reason, n.created,
                n.read_at
         FROM notification n JOIN run r ON r.id = n.run_id
         JOIN issue i ON i.id = r.issue_id JOIN project p ON p.id = r.project_id
         WHERE n.user_id = ?1 ORDER BY n.id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![user_id, MAX_LISTED], |row| {
        Ok(Notification {
            id: row.get(0)?,
            run_id: row.get(1)?,
            issue: row.get(2)?,
            outcome: row.get(3)?,
            reason: row.get(4)?,
            created: row.get(5)?,
            read_at: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn unread_count(conn: &Connection, user_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM notification WHERE user_id = ?1 AND read_at IS NULL",
        [user_id],
        |row| row.get(0),
    )?)
}

/// Marks everything the person has not read, up to and including `up_to`, as
/// read; returns how many that were.
pub fn mark_read(
    tx: &Transaction<'_>,
    now: i64,
    user_id: i64,
    up_to: i64,
) -> Result<usize, StoreError> {
    Ok(tx.execute(
        "UPDATE notification SET read_at = ?1
         WHERE user_id = ?2 AND id <= ?3 AND read_at IS NULL",
        params![now, user_id, up_to],
    )?)
}
