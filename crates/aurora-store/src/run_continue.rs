//! Continuing the work of an earlier run.
//!
//! A run of a card with an open change goes on from the newest revision of it,
//! so that its own revision holds the earlier ones. A run that was stopped (by
//! its time limit, a budget, the provider's usage limit or a crash) also leaves
//! its working copy kept with changes, and the next run takes over that state,
//! uncommitted files included.
//!
//! **The new run gets a working copy of its own** on a new branch: at the
//! revision, or at the head of the earlier copy with that copy's uncommitted
//! files (the provider's `prepare_at` and `prepare_continuing`). Earlier copies
//! and branches are only read, so nothing of the old work can be lost, and a
//! failure half way is cleaned up.
//!
//! This module only decides and records, in the transaction that renders the
//! first message; the runner makes the copy ([`target`]) and falls back with
//! [`fall_back_to_revision`] or [`fall_back`] when it cannot.
//!
//! **Across machines.** A revision made elsewhere is continued too: the run
//! fails when the machine that starts it cannot get the commit ([`origin`]
//! says where it is). Uncommitted files never leave the machine that holds
//! them, and the first message says so.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::projects::{conflict, not_found};

/// The earlier work a run continues: a kept working copy, or a revision of
/// the card's change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earlier {
    pub run_id: i64,
    /// The folder of the earlier copy, when its state is carried over.
    pub path: Option<String>,
    /// The revision the earlier run added to the card's change.
    pub revision: Option<String>,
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

/// The newest revision of the card's change, while it is being worked on.
struct Newest {
    revision: String,
    run_id: i64,
    base_ref: Option<String>,
    base_commit: String,
    files: i64,
}

/// Wherever it was made. `None` also when its base is not recorded.
fn newest_revision(conn: &Connection, issue_id: i64) -> Result<Option<Newest>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT v.revision, v.run_id, r.base_ref, r.base_commit, r.changed_files
             FROM change c JOIN change_revision v ON v.change_id = c.id
                  JOIN run r ON r.id = v.run_id
             WHERE c.issue_id = ?1 AND c.state IN ('open', 'published')
             ORDER BY v.id DESC LIMIT 1",
            params![issue_id],
            |row| {
                let base_commit: Option<String> = row.get(3)?;
                Ok(match base_commit {
                    Some(base_commit) => Some(Newest {
                        revision: row.get(0)?,
                        run_id: row.get(1)?,
                        base_ref: row.get(2)?,
                        base_commit,
                        files: row.get(4)?,
                    }),
                    None => None,
                })
            },
        )
        .optional()?
        .flatten())
}

/// Whether a queued run has a revision to continue from once it starts with a
/// working copy.
pub fn will_continue(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    let this: Option<(i64, bool)> = conn
        .query_row(
            "SELECT issue_id, fresh FROM run WHERE id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match this {
        Some((issue_id, false)) => newest_revision(conn, issue_id)?.is_some(),
        _ => false,
    })
}

/// Where the work of run `run_id` is: the worker it ran on (`None`: this
/// server) and its branch.
pub fn origin(
    conn: &Connection,
    run_id: i64,
) -> Result<(Option<String>, Option<String>), StoreError> {
    Ok(conn.query_row(
        "SELECT w.name, r.branch FROM run r LEFT JOIN workers w ON w.id = r.worker_id
         WHERE r.id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// What a stopped run left on another machine than the one of run `run_id`,
/// which cannot be carried over: a paragraph saying so. Only the latest run of
/// the card that started counts.
fn left_elsewhere(conn: &Connection, run_id: i64) -> Result<Option<String>, StoreError> {
    #[allow(clippy::type_complexity)]
    let found: Option<(i64, String, bool, bool, String, i64, Option<String>)> = conn
        .query_row(
            "SELECT p.id, p.status, p.limit_hit <> 0, p.budget_stop IS NOT NULL,
                    COALESCE(p.error, ''), p.changed_files, w.name
             FROM run r JOIN run p ON p.issue_id = r.issue_id AND p.id < r.id
                  LEFT JOIN workers w ON w.id = p.worker_id
             WHERE r.id = ?1 AND r.fresh = 0 AND r.worktree_state = 'created'
               AND p.started IS NOT NULL
               AND p.worktree_state = 'kept' AND p.has_changes
               AND (r.worker_id IS NOT NULL OR p.worker_id IS NOT NULL)
               AND p.id = (SELECT MAX(id) FROM run
                           WHERE issue_id = r.issue_id AND id < r.id AND started IS NOT NULL
                             AND question_id IS NULL)",
            [run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, status, limit_hit, budget, error, files, worker)) = found else {
        return Ok(None);
    };
    let Some(why) = why_it_ended(&status, limit_hit, budget, &error) else {
        return Ok(None);
    };
    if files == 0 {
        return Ok(None);
    }
    let place = worker.map_or_else(|| "the server".to_string(), |name| format!("worker {name}"));
    Ok(Some(format!(
        "Run {id} was stopped ({why}) and left {files} uncommitted file(s) in its working copy \
         on {place}. They cannot be carried over and are not in this working copy."
    )))
}

/// Whether the work of run `run_id` was built on the run `earlier`.
fn built_on(conn: &Connection, mut run_id: i64, earlier: i64) -> Result<bool, StoreError> {
    while run_id > earlier {
        let from: Option<i64> = conn
            .query_row(
                "SELECT continues_run FROM run WHERE id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        match from {
            Some(from) if from < run_id => run_id = from,
            _ => break,
        }
    }
    Ok(run_id == earlier)
}

/// The earlier work the run `run_id` would continue, if any:
///
/// * for a run of this server, the card's latest run that started, when that
///   one was stopped and left a kept copy of this server with changes in the
///   same repository, and that copy holds the newest revision of the card's
///   open change (if any);
/// * else the newest revision of that change, wherever it was made.
///
/// `None` for a run started fresh or without a working copy.
pub fn find(conn: &Connection, run_id: i64) -> Result<Option<Earlier>, StoreError> {
    #[allow(clippy::type_complexity)]
    let this: Option<(i64, bool, Option<String>, Option<String>, bool)> = conn
        .query_row(
            "SELECT issue_id, fresh, worktree_state, worktree_repo, worker_id IS NULL
             FROM run WHERE id = ?1",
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
    if fresh || state.as_deref() != Some("created") {
        return Ok(None);
    }
    let newest = newest_revision(conn, issue_id)?;
    if local
        && let Some(stopped) = stopped_copy(conn, run_id, issue_id, repo.as_deref())?
        && match &newest {
            Some(newest) => built_on(conn, stopped.run_id, newest.run_id)?,
            None => true,
        }
    {
        return Ok(Some(stopped));
    }
    Ok(newest.map(|newest| Earlier {
        run_id: newest.run_id,
        path: None,
        revision: Some(newest.revision),
        base_ref: newest.base_ref,
        base_commit: newest.base_commit,
        ahead: 0,
        files: newest.files,
        why: "",
    }))
}

/// The kept copy of the card's latest run that started, when it was stopped.
fn stopped_copy(
    conn: &Connection,
    run_id: i64,
    issue_id: i64,
    repo: Option<&str>,
) -> Result<Option<Earlier>, StoreError> {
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
               AND p.question_id IS NULL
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
    let (Some(why), Some(path), Some(_), Some(base_commit)) = (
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
        path: Some(path),
        revision: revision_of(conn, id)?,
        base_ref,
        base_commit,
        ahead,
        files,
        why,
    }))
}

fn revision_of(conn: &Connection, run_id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT revision FROM change_revision WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Who made the revision of run `run_id`, and how many files it changed (the
/// run's own count is only of those left uncommitted).
fn made_by(conn: &Connection, run_id: i64) -> Result<(String, i64), StoreError> {
    Ok(conn.query_row(
        "SELECT u.name, v.files_changed
         FROM change_revision v JOIN run r ON r.id = v.run_id
         JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
         WHERE v.run_id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// What the first message says about the work carried over.
fn paragraph(conn: &Connection, earlier: &Earlier) -> Result<String, StoreError> {
    Ok(match (&earlier.path, &earlier.revision) {
        (None, Some(revision)) => {
            revision_paragraph(earlier.run_id, made_by(conn, earlier.run_id)?, revision)
        }
        _ => format!(
            "Earlier work on this card was stopped ({why}, run {id}) and its state was carried \
             into this working copy: {ahead} commit(s) and {files} uncommitted file(s), on the \
             branch this one started from. That work is partial. Review it first (look at git \
             log and git status, and run what it touches) before going on, and do not redo what \
             is done.",
            why = earlier.why,
            id = earlier.run_id,
            ahead = earlier.ahead,
            files = earlier.files,
        ),
    })
}

fn revision_paragraph(run_id: i64, (agent, files): (String, i64), revision: &str) -> String {
    format!(
        "This card has a change that is still open, so this working copy continues from its \
         newest revision ({short}, made by {agent} in run {run_id}, {files} file(s) changed) \
         and not from the base \
         branch. The earlier commits are already here: build on them and do not redo them. \
         Commit on top; do not rebase or rewrite them.",
        short = revision.get(..12).unwrap_or(revision),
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
    let earlier = find(tx, run_id)?;
    let carried = earlier.as_ref().is_some_and(|e| e.path.is_some());
    let mut note = match &earlier {
        Some(earlier) => Some(paragraph(tx, earlier)?),
        None => None,
    };
    if !carried && let Some(left) = left_elsewhere(tx, run_id)? {
        note = Some(match note {
            Some(note) => format!("{note} {left}"),
            None => left,
        });
    }
    let Some(note) = note else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE run SET continues_run = ?1, continue_note = ?2,
                        message = CASE WHEN ?3 THEN message || char(10) || char(10) || ?2
                                       ELSE message END
         WHERE id = ?4 AND status = 'starting'",
        params![
            earlier.as_ref().map(|e| e.run_id),
            note,
            extend_message,
            run_id
        ],
    )?;
    Ok(earlier)
}

/// The earlier work the run `run_id` was set to continue, as it is now. `None`
/// when it does not continue anything. `path` is set when a stopped run's copy
/// is to be carried over.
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
    let revision = revision_of(conn, from)?;
    conn.query_row(
        // A folder is only offered when both runs are this server's.
        "SELECT CASE WHEN worker_id IS NULL
                          AND (SELECT worker_id FROM run WHERE id = ?2) IS NULL
                     THEN worktree_path END,
                base_ref, base_commit, ahead, changed_files, status,
                limit_hit <> 0, budget_stop IS NOT NULL, COALESCE(error, ''),
                COALESCE(worktree_state = 'kept' AND has_changes, 0)
         FROM run WHERE id = ?1",
        [from, run_id],
        |row| {
            let status: String = row.get(5)?;
            let error: String = row.get(8)?;
            let stopped = why_it_ended(&status, row.get(6)?, row.get(7)?, &error).is_some();
            let kept: bool = row.get(9)?;
            let path: Option<String> = row.get(0)?;
            let base_commit: Option<String> = row.get(2)?;
            // Without a revision the copy is all there is: a failure to read
            // it is then reported, not passed over.
            let path = path.filter(|_| (stopped && kept) || revision.is_none());
            let Some(base_commit) = base_commit else {
                return Ok(None);
            };
            Ok(Some(Earlier {
                run_id: from,
                path,
                revision: revision.clone(),
                base_ref: row.get(1)?,
                base_commit,
                ahead: row.get(3)?,
                files: row.get(4)?,
                why: "",
            }))
        },
    )
    .optional()
    .map(Option::flatten)
    .map_err(StoreError::from)
}

fn replace_note(
    tx: &Transaction<'_>,
    run_id: i64,
    continues: Option<i64>,
    note: &str,
) -> Result<(), StoreError> {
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
    tx.execute(
        "UPDATE run SET continues_run = ?1, continue_note = ?2,
                        message = replace(message, ?3, ?2)
         WHERE id = ?4",
        params![continues, note, old, run_id],
    )?;
    Ok(())
}

/// The stopped run's copy could not be carried over, but the revision it added
/// to the card's change is there: the run goes on from that. One transaction.
pub fn fall_back_to_revision(
    tx: &Transaction<'_>,
    run_id: i64,
    why: &str,
) -> Result<(), StoreError> {
    let Some(earlier) = target(tx, run_id)? else {
        return Err(conflict("the run does not continue earlier work"));
    };
    let Some(revision) = &earlier.revision else {
        return Err(conflict("the earlier run added no revision"));
    };
    let note = format!(
        "{} Files that run left uncommitted could not be carried over ({why}).",
        revision_paragraph(earlier.run_id, made_by(tx, earlier.run_id)?, revision),
    );
    replace_note(tx, run_id, Some(earlier.run_id), &note)
}

/// The earlier work could not be carried over (it is missing or damaged): the
/// run starts fresh and the first message and the run say so. One transaction.
/// `Conflict` when the run is no longer one that continues earlier work.
pub fn fall_back(tx: &Transaction<'_>, run_id: i64, why: &str) -> Result<(), StoreError> {
    let note = format!(
        "Earlier work on this card could not be carried over ({why}), so this run starts \
         from the base branch as usual. Check the earlier run's branch or kept working copy \
         if you need what it left."
    );
    replace_note(tx, run_id, None, &note)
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
