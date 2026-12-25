//! Working copies of finished runs that are still kept on this server, and
//! the record of removing one.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::projects::emit_as;

/// How the note of a copy removed after its run ended begins. Such a run may
/// have had changes: they are in the base branch or on the run's branch.
pub const REMOVED_LATER: &str = "removed later";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptCopy {
    pub run: i64,
    pub repo: String,
    pub path: String,
    pub branch: String,
    pub base_ref: Option<String>,
    /// The line the card's change was last integrated into.
    pub integrated_into: Option<String>,
    /// A run of the card is going, and may be taking over from this copy.
    pub card_busy: bool,
}

const SELECT: &str = "SELECT r.id, r.worktree_repo, r.worktree_path, r.branch,
        r.base_ref,
        (SELECT i.target FROM change_integration i JOIN change c ON c.id = i.change_id
         WHERE c.issue_id = r.issue_id AND i.state = 'integrated'
         ORDER BY i.id DESC LIMIT 1),
        EXISTS (SELECT 1 FROM run a
                WHERE a.issue_id = r.issue_id AND a.status IN ('starting', 'running'))
     FROM run r
     WHERE r.worktree_state = 'kept' AND r.worker_id IS NULL
       AND r.status NOT IN ('queued', 'starting', 'running')
       AND r.worktree_repo IS NOT NULL AND r.worktree_path IS NOT NULL AND r.branch IS NOT NULL";

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<KeptCopy> {
    Ok(KeptCopy {
        run: row.get(0)?,
        repo: row.get(1)?,
        path: row.get(2)?,
        branch: row.get(3)?,
        base_ref: row.get(4)?,
        integrated_into: row.get(5)?,
        card_busy: row.get(6)?,
    })
}

/// Every kept copy of this server, newest run first.
pub fn kept(conn: &Connection) -> Result<Vec<KeptCopy>, StoreError> {
    let mut stmt = conn.prepare(&format!("{SELECT} ORDER BY r.id DESC"))?;
    let found = stmt.query_map([], row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(found)
}

pub fn find(conn: &Connection, run_id: i64) -> Result<Option<KeptCopy>, StoreError> {
    Ok(conn
        .query_row(&format!("{SELECT} AND r.id = ?1"), [run_id], row)
        .optional()?)
}

/// Records that the kept copy of `run_id` is gone, with its event. `false`
/// (nothing changed) when it was not kept, so a repeat writes nothing.
pub fn record_removed(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    run_id: i64,
    branch_kept: bool,
) -> Result<bool, StoreError> {
    let note = if branch_kept {
        format!("{REMOVED_LATER}: the folder; its commits stay on the branch")
    } else {
        format!("{REMOVED_LATER}: the folder and the branch; the work is in the base branch")
    };
    let changed = tx.execute(
        "UPDATE run SET worktree_state = 'removed', worktree_note = ?1
         WHERE id = ?2 AND worktree_state = 'kept'",
        params![note, run_id],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    let project: i64 = tx.query_row(
        "SELECT project_id FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    emit_as(
        tx,
        now,
        actor,
        Some(project),
        "run",
        run_id,
        "run.worktree_removed",
        &json!({ "branch_kept": branch_kept }),
    )?;
    Ok(true)
}
