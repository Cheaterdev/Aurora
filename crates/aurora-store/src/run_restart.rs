//! Restarting a run that ended at the model provider's usage limit, and giving
//! a run that reported it could not finish one more try ([`try_again`]).
//!
//! [`finish_run`](crate::runs::finish_run) decides in the same transaction
//! that records the limit: one new `queued` run of the same agent, issue and
//! context, with `not_before` set to the reset time plus a margin, or, when the
//! provider gave no reset time, a configurable wait, tried a few times. The
//! waiting run is an ordinary queued row, so it survives a restart of the
//! server, and the unique index on `restart_of` makes a second one impossible.
//! Gates, budgets and the queue limits apply when it is promoted, as for any
//! start. Everything that depends on the clock takes `now` from the caller.

use std::sync::atomic::{AtomicI64, Ordering};

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::auth::Principal;
use crate::contexts::Pick;
use crate::projects::{conflict, not_found};
use crate::runs::{self, Limits, NewRun};

/// How long after the reported reset the restart starts.
pub const MARGIN_MS: i64 = 60_000;
/// Restarts in a row after reported reset times; a provider that keeps
/// reporting a reset that does not hold must not keep a card busy for ever.
pub const MAX_KNOWN_CHAIN: i64 = 10;
/// The wait and the number of tries when the reset time is not known.
pub const DEFAULT_UNKNOWN_WAIT_MS: i64 = 3_600_000;
pub const DEFAULT_UNKNOWN_TRIES: i64 = 3;

static UNKNOWN_WAIT_MS: AtomicI64 = AtomicI64::new(DEFAULT_UNKNOWN_WAIT_MS);
static UNKNOWN_TRIES: AtomicI64 = AtomicI64::new(DEFAULT_UNKNOWN_TRIES);

/// Sets the wait and the number of tries used when the provider did not say
/// when the limit resets. Called once at start-up.
pub fn set_unknown_reset_policy(wait_ms: i64, tries: i64) {
    UNKNOWN_WAIT_MS.store(wait_ms.max(1_000), Ordering::Relaxed);
    UNKNOWN_TRIES.store(tries.max(0), Ordering::Relaxed);
}

/// When and how many times in a row a restart is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Plan {
    /// `None`: as soon as the runner has room.
    pub not_before: Option<i64>,
    pub attempt: i64,
    /// Whether a message a person wrote goes on to the new run.
    pub keep_message: bool,
}

/// Why the card no longer needs a restart of `restart_of`; `this` is the
/// waiting restart itself, which is not a newer run. `None`: it still does.
pub(crate) fn problem(
    tx: &Transaction<'_>,
    restart_of: i64,
    this: Option<i64>,
) -> Result<Option<String>, StoreError> {
    // Issue, reason, context, the agent's user, archived, assignee, card done.
    type Row = (i64, String, Option<i64>, i64, bool, Option<i64>, bool);
    let found: Option<Row> = tx
        .query_row(
            "SELECT r.issue_id, r.reason, r.context_id, a.user_id, i.archived <> 0,
                    i.assignee_id, c.state_type IN ('completed', 'canceled')
             FROM run r JOIN agent a ON a.id = r.agent_id
                        JOIN issue i ON i.id = r.issue_id
                        JOIN \"column\" c ON c.id = i.column_id
             WHERE r.id = ?1",
            [restart_of],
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
    let Some((issue_id, reason, context_id, agent_user, archived, assignee, finished)) = found
    else {
        return Ok(Some("the run is gone".to_string()));
    };
    if archived {
        return Ok(Some("issue archived".to_string()));
    }
    if finished {
        return Ok(Some("card completed".to_string()));
    }
    // A card may be on a copy of the run's agent, made for the card's area.
    let still_theirs = match assignee {
        Some(user) => user == agent_user || crate::teams::stands_for(tx, user)? == Some(agent_user),
        None => false,
    };
    if reason == "assigned" && !still_theirs {
        return Ok(Some("card no longer assigned to the agent".to_string()));
    }
    if let Some(id) = context_id {
        let archived: bool = tx.query_row(
            "SELECT status = 'archived' FROM agent_context WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?;
        if archived {
            return Ok(Some("context archived".to_string()));
        }
    }
    let newer: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND id > ?2 AND id <> ?3
                        AND question_id IS NULL AND review_of IS NULL)",
        params![issue_id, restart_of, this.unwrap_or(0)],
        |row| row.get(0),
    )?;
    if newer {
        return Ok(Some("a newer run exists".to_string()));
    }
    Ok(None)
}

/// Whether the limited run `run_id` is restarted, and when.
pub(crate) fn plan(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    reset_at: Option<i64>,
) -> Result<Option<Plan>, StoreError> {
    let (auto, enabled, attempt): (bool, bool, i64) = tx.query_row(
        "SELECT a.auto_restart, a.enabled, r.restart_attempt
         FROM run r JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if !auto || !enabled {
        return Ok(None);
    }
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE restart_of = ?1)",
        [run_id],
        |row| row.get(0),
    )?;
    if taken || problem(tx, run_id, None)?.is_some() {
        return Ok(None);
    }
    let attempt = attempt + 1;
    let not_before = match reset_at {
        Some(reset) if attempt <= MAX_KNOWN_CHAIN => Some(reset.max(now) + MARGIN_MS),
        Some(_) => return Ok(None),
        None if attempt <= UNKNOWN_TRIES.load(Ordering::Relaxed) => {
            Some(now + UNKNOWN_WAIT_MS.load(Ordering::Relaxed))
        }
        None => return Ok(None),
    };
    Ok(Some(Plan {
        not_before,
        attempt,
        keep_message: true,
    }))
}

/// Queues the restart of `run_id`. `Ok(None)` when the run cannot be created
/// now (another run of the card is active, the run limits refuse); the limited
/// run then simply stays as it ended.
pub(crate) fn queue(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    plan: Plan,
) -> Result<Option<i64>, StoreError> {
    let detail = runs::get_run(tx, run_id)?;
    let (boot_id, comment_id, base_branch): (Option<String>, Option<i64>, Option<String>) = tx
        .query_row(
            "SELECT boot_id, trigger_comment_id, requested_base_branch FROM run WHERE id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    let run = &detail.run;
    // A reviewer's run keeps what it was asked; no longer askable, no restart.
    let review: Option<i64> =
        tx.query_row("SELECT review_of FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })?;
    let asked = match review {
        Some(review) => match crate::reviews::reviewer_prompt(tx, review) {
            Ok(text) => Some(text),
            Err(StoreError::Rejected(_)) => return Ok(None),
            Err(err) => return Err(err),
        },
        None => None,
    };
    let edited = asked.is_some() || (run.edited && plan.keep_message);
    let new = NewRun {
        agent_id: run.agent_id,
        project: run.project.clone(),
        number: run.issue_number,
        reason: run.reason,
        trigger_event_id: None,
        // A message a person wrote is kept; any other is rendered again when
        // the run starts, so it names the state of the card then.
        message: asked.or_else(|| edited.then(|| detail.message.clone())),
        template_source: None,
        template_id: None,
        edited,
        boot_id: boot_id.unwrap_or_default(),
        failed: None,
        worktree_root: None,
        base_branch,
        comment_id,
        // No room at all: the run waits in the queue; the scheduler promotes it.
        limits: Some(Limits {
            max_runs: 0,
            max_queued_per_agent: i64::MAX,
            max_queue_wait_ms: 0,
        }),
    };
    // A team's thread on the card is found again when the restart starts.
    let chosen = match run.context_id {
        Some(id) if !crate::threads::is_thread(tx, id)? => Some(id),
        _ => None,
    };
    let pick = match (run.project_context_id, chosen) {
        (None, Some(id)) => Pick::Id(id),
        _ => Pick::Auto,
    };
    let issue: i64 = tx.query_row("SELECT issue_id FROM run WHERE id = ?1", [run_id], |row| {
        row.get(0)
    })?;
    let create = if crate::parents::is_checking(tx, issue)? {
        runs::create_whole_check_run
    } else {
        runs::create_run_choosing
    };
    let created = match create(tx, now, None, new, &pick) {
        Ok(created) => created,
        Err(StoreError::Rejected(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let id = created.run.id;
    tx.execute(
        "UPDATE run SET not_before = ?1, restart_of = ?2, restart_attempt = ?3 WHERE id = ?4",
        params![plan.not_before, run_id, plan.attempt, id],
    )?;
    if let Some(review) = review {
        crate::card_review::mark_run(tx, id, review)?;
    }
    Ok(Some(id))
}

/// Queues the builder of `run_id` once more because its work was sent back;
/// the findings are in the message rendered when it starts. `false` when the
/// run cannot be made.
pub(crate) fn rework(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<bool, StoreError> {
    once_more(tx, now, run_id, false)
}

fn once_more(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    keep_message: bool,
) -> Result<bool, StoreError> {
    let enabled: bool = tx.query_row(
        "SELECT a.enabled FROM run r JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE restart_of = ?1)",
        [run_id],
        |row| row.get(0),
    )?;
    if !enabled || taken || problem(tx, run_id, None)?.is_some() {
        return Ok(false);
    }
    let plan = Plan {
        not_before: None,
        attempt: 0,
        keep_message,
    };
    Ok(queue(tx, now, run_id, plan)?.is_some())
}

/// A person answered what `run_id` needed them for: queues its team once more,
/// in the same workflow step; the answer is among the comments of the message
/// rendered when it starts. `false` when this cannot be done: the card has
/// moved on, the run cannot be made, or it was a reviewer's or a batch's run,
/// which have their own way on.
pub fn answered(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<bool, StoreError> {
    let single: bool = tx.query_row(
        "SELECT review_of IS NULL AND workflow_batch IS NULL FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    if !single || !rework(tx, now, run_id)? {
        return Ok(false);
    }
    keep_step(tx, run_id)?;
    Ok(true)
}

/// A person starts a run that ended badly once more, in the same workflow step
/// and with the message a person wrote for it. A conflict when this cannot be
/// done from here: the card has moved on, no run can be made, or the run
/// belongs to a batch.
pub fn retry(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    run_id: i64,
) -> Result<(), StoreError> {
    crate::inbox_triage::person_only(actor, "try a run again")?;
    let single: bool = tx.query_row(
        "SELECT workflow_batch IS NULL FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    if !single || !once_more(tx, now, run_id, true)? {
        return Err(conflict(
            "this run cannot be tried again from here; open the card to start one",
        ));
    }
    keep_step(tx, run_id)
}

/// Puts the restart of `run_id` in the same workflow step, so that what follows
/// a success still follows.
fn keep_step(tx: &Transaction<'_>, run_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE run SET (workflow_id, workflow_version, workflow_node, workflow_link,
                         workflow_round, workflow_message, plan_version) =
             (SELECT workflow_id, workflow_version, workflow_node, workflow_link,
                     workflow_round, workflow_message, plan_version
              FROM run WHERE id = ?1)
         WHERE restart_of = ?1",
        [run_id],
    )?;
    Ok(())
}

/// Whether `run_id` is the second try of a run that could not finish, or a
/// restart of that try. A person's answer in between starts the count again.
pub(crate) fn had_second_try(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "WITH RECURSIVE earlier(id, next) AS (
             SELECT restart_of, created FROM run WHERE id = ?1
             UNION
             SELECT r.restart_of, r.created FROM run r JOIN earlier e ON r.id = e.id
         )
         SELECT EXISTS (
             SELECT 1 FROM earlier e JOIN run r ON r.id = e.id
             WHERE r.outcome = 'needs_person'
               AND NOT EXISTS (SELECT 1 FROM comment m JOIN user h ON h.id = m.author_id
                               WHERE m.issue_id = r.issue_id AND m.deleted IS NULL
                                 AND h.kind = 'human' AND m.body NOT LIKE '[Aurora]%'
                                 AND m.created >= COALESCE(r.finished, r.created)
                                 AND m.created <= e.next))",
        [run_id],
        |row| row.get(0),
    )?)
}

/// Queues one more try of `run_id`, which reported that it could not finish.
/// `false` when the card does not take one: it had it already, it has moved on,
/// or no run can be made. Planning and batch runs have their own handling of a
/// run that did not get through, and a mention asked for one answer.
pub(crate) fn try_again(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<bool, StoreError> {
    let (issue_id, enabled, attempt, single): (i64, bool, i64, bool) = tx.query_row(
        "SELECT r.issue_id, a.enabled, r.restart_attempt,
                r.reason <> 'mentioned' AND r.workflow_batch IS NULL
         FROM run r JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if !enabled
        || !single
        || crate::idea_planner::is_planning_card(tx, issue_id)?
        || had_second_try(tx, run_id)?
        || problem(tx, run_id, None)?.is_some()
    {
        return Ok(false);
    }
    let plan = Plan {
        not_before: None,
        attempt,
        keep_message: true,
    };
    if queue(tx, now, run_id, plan)?.is_none() {
        return Ok(false);
    }
    keep_step(tx, run_id)?;
    Ok(true)
}

/// A person starts a waiting restart now instead of at the reset time.
/// `Conflict` when the run is not a queued run that waits for a time.
pub fn start_now(tx: &Transaction<'_>, run_id: i64) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE run SET not_before = NULL
         WHERE id = ?1 AND status = 'queued' AND not_before IS NOT NULL",
        [run_id],
    )?;
    if changed == 1 {
        return Ok(());
    }
    let exists: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE id = ?1)",
        [run_id],
        |row| row.get(0),
    )?;
    if exists {
        Err(conflict("the run is not waiting for a time"))
    } else {
        Err(not_found("run"))
    }
}
