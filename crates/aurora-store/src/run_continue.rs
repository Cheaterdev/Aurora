//! Continuing the unfinished work of an earlier run.
//!
//! A run that was stopped (by its time limit, a budget, the provider's usage
//! limit or a crash) leaves its working copy kept with changes, and the next
//! run of the card used to start from the base branch and do it again. Now a
//! new run of a card whose latest run that did start ended that way, and left a
//! kept working copy of this server with changes, continues in that state.
//!
//! **The new run gets a working copy of its own** on a new branch, started
//! from the head of the earlier copy, with the earlier copy's uncommitted files
//! carried over (see the git provider's `prepare_continuing`). That is the
//! safer of the two ways: the earlier copy and its branch are only read, so
//! nothing of the old work can be lost or overwritten, a failure half way is
//! cleaned up and falls back to a fresh start, and the earlier copy stays for a
//! person until they remove it.
//!
//! This module only decides and records, in the transaction that renders the
//! first message; the runner makes the copy ([`target`]) and falls back with
//! [`fall_back`] when it cannot.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::projects::{conflict, not_found};

/// The earlier run's kept working copy a run continues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earlier {
    pub run_id: i64,
    /// The folder of the earlier copy.
    pub path: String,
    /// Its branch.
    pub branch: String,
    /// The line the earlier run was started from, and the revision of it:
    /// what the new run's changes are measured from too.
    pub base_ref: Option<String>,
    pub base_commit: String,
    /// Commits beyond the base and files changed and not committed.
    pub ahead: i64,
    pub files: i64,
    /// How the earlier run ended, in words for the first message.
    pub why: &'static str,
}

fn why_it_ended(status: &str, limit_hit: bool, budget: bool, error: &str) -> Option<&'static str> {
    match status {
        "failed" if error.starts_with("timed out") => Some("it ran out of time"),
        "failed" => Some("its process failed"),
        "interrupted" => Some("the server stopped during it"),
        "canceled" if limit_hit => Some("the model provider's usage limit was reached"),
        "canceled" if budget => Some("its budget was reached"),
        // Succeeded, or canceled by a person: finished on purpose.
        _ => None,
    }
}

/// The earlier run `run_id` would continue, if any: its card's latest run that
/// started, when that one was stopped and left a kept copy of this server with
/// changes in the same repository. `None` for a run started fresh, a run of a
/// worker or without a working copy.
pub fn find(conn: &Connection, run_id: i64) -> Result<Option<Earlier>, StoreError> {
    #[allow(clippy::type_complexity)]
    let this: Option<(i64, bool, Option<String>, Option<String>, bool)> = conn
        .query_row(
            "SELECT r.issue_id, r.fresh, r.worktree_state, r.worktree_repo,
                    a.placement = 'server' AND r.worker_id IS NULL
             FROM run r JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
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
    let Some((issue_id, fresh, state, repo, local)) = this else {
        return Err(not_found("run"));
    };
    if fresh || !local || state.as_deref() != Some("created") {
        return Ok(None);
    }
    #[allow(clippy::type_complexity)]
    let earlier: Option<(
        i64,
        String,
        bool,
        bool,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        i64,
        i64,
        bool,
    )> = conn
        .query_row(
            "SELECT p.id, p.status, p.limit_hit <> 0, p.budget_stop IS NOT NULL,
                    COALESCE(p.error, ''), p.worktree_state, p.worktree_path, p.branch,
                    p.base_ref, p.base_commit, p.has_changes, p.ahead, p.changed_files,
                    p.worker_id IS NULL AND COALESCE(p.worktree_repo, '') = COALESCE(?3, '')
             FROM run p WHERE p.issue_id = ?1 AND p.id < ?2 AND p.started IS NOT NULL
             ORDER BY p.id DESC LIMIT 1",
            params![issue_id, run_id, repo],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                    row.get(13)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id,
        status,
        limit_hit,
        budget,
        error,
        state,
        path,
        branch,
        base_ref,
        base_commit,
        has_changes,
        ahead,
        files,
        same_repo,
    )) = earlier
    else {
        return Ok(None);
    };
    let (Some(why), Some(path), Some(branch), Some(base_commit)) = (
        why_it_ended(&status, limit_hit, budget, error.as_deref().unwrap_or("")),
        path,
        branch,
        base_commit,
    ) else {
        return Ok(None);
    };
    if state.as_deref() != Some("kept") || !has_changes || !same_repo {
        return Ok(None);
    }
    Ok(Some(Earlier {
        run_id: id,
        path,
        branch,
        base_ref,
        base_commit,
        ahead,
        files,
        why,
    }))
}

/// What the first message says about the work carried over.
fn paragraph(earlier: &Earlier) -> String {
    format!(
        "Earlier work on this card was stopped ({why}, run {id}) and its state was carried \
         into this working copy: {ahead} commit(s) and {files} uncommitted file(s), on the \
         branch this one started from. That work is partial. Review it first (look at git \
         log and git status, and run what it touches) before going on, and do not redo what \
         is done.",
        why = earlier.why,
        id = earlier.run_id,
        ahead = earlier.ahead,
        files = earlier.files,
    )
}

/// Decides, in the transaction that starts the run `run_id`, whether it
/// continues earlier work, and records it. The first message gets a paragraph
/// about it, unless `extend_message` is false (a person wrote it). A repeat does
/// nothing. Returns what is continued.
pub fn apply(
    tx: &Transaction<'_>,
    run_id: i64,
    extend_message: bool,
) -> Result<Option<Earlier>, StoreError> {
    let done: bool = tx.query_row(
        "SELECT continues_run IS NOT NULL OR continue_note IS NOT NULL FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    if done {
        return Ok(None);
    }
    let Some(earlier) = find(tx, run_id)? else {
        return Ok(None);
    };
    let note = paragraph(&earlier);
    tx.execute(
        "UPDATE run SET continues_run = ?1, continue_note = ?2,
                        message = CASE WHEN ?3 THEN message || char(10) || char(10) || ?2
                                       ELSE message END
         WHERE id = ?4 AND status = 'starting'",
        params![earlier.run_id, note, extend_message, run_id],
    )?;
    Ok(Some(earlier))
}

/// The earlier copy the run `run_id` was set to continue, as it is now. `None`
/// when it does not continue anything.
pub fn target(conn: &Connection, run_id: i64) -> Result<Option<Earlier>, StoreError> {
    let from: Option<i64> = conn
        .query_row(
            "SELECT continues_run FROM run WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(from) = from else {
        return Ok(None);
    };
    #[allow(clippy::type_complexity)]
    let found: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
    )> = conn
        .query_row(
            "SELECT worktree_path, branch, base_ref, base_commit, ahead, changed_files
             FROM run WHERE id = ?1",
            [from],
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
        )
        .optional()?;
    Ok(match found {
        Some((Some(path), Some(branch), base_ref, Some(base_commit), ahead, files)) => {
            Some(Earlier {
                run_id: from,
                path,
                branch,
                base_ref,
                base_commit,
                ahead,
                files,
                why: "",
            })
        }
        _ => None,
    })
}

/// The copy could not be carried over (it is missing or damaged): the run
/// starts fresh and the first message and the run say so. One transaction.
/// `Conflict` when the run is no longer one that continues earlier work.
pub fn fall_back(tx: &Transaction<'_>, run_id: i64, why: &str) -> Result<(), StoreError> {
    let old: Option<String> = tx
        .query_row(
            "SELECT continue_note FROM run WHERE id = ?1 AND continues_run IS NOT NULL",
            [run_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(old) = old else {
        return Err(conflict("the run does not continue earlier work"));
    };
    let note = format!(
        "Earlier work on this card could not be carried over ({why}), so this run starts \
         from the base branch as usual. Check the earlier run's kept working copy if you \
         need what it left."
    );
    tx.execute(
        "UPDATE run SET continues_run = NULL, continue_note = ?1,
                        message = replace(message, ?2, ?1)
         WHERE id = ?3",
        params![note, old, run_id],
    )?;
    Ok(())
}

/// A person asks a run that has not started yet to start fresh.
pub fn mark_fresh(tx: &Transaction<'_>, run_id: i64) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE run SET fresh = 1 WHERE id = ?1 AND status IN ('queued', 'starting')
                                    AND continues_run IS NULL",
        [run_id],
    )?;
    if changed == 1 {
        Ok(())
    } else {
        Err(conflict("the run has started"))
    }
}
