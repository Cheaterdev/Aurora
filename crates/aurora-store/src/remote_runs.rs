//! Remote runs: runs of an agent placed on a worker
//! ([`crate::agents::PLACEMENT_WORKER`]). The server's scheduler never starts them;
//! they wait `queued` until a worker claims one.
//!
//! * [`claim`] picks the oldest queued run the worker may take and promotes it
//!   (`run.promoted` with `worker_id`) under a fresh lease that runs
//!   [`workers::Settings::lease_secs`] from now.
//! * [`heartbeat`] (every poll) renews the lease of each run the worker lists
//!   under its lease id and says which to abandon and which to stop.
//! * [`started`] and [`finish`] report the process; [`finish`] calls
//!   [`runs::finish_run`].
//! * [`request_cancel`] asks the worker to stop a run (`run.cancel_requested`);
//!   the run ends when the worker reports it, or when the lease runs out.
//!   [`request_stop`] does the same for one of the server's own limits (the
//!   reported cost, the transcript size cap) and keeps the reason for the end.
//! * [`output_at`] and [`record_output`] track how much of the output the
//!   worker streams is in the run's transcript (the HTTP layer appends it).
//! * [`requeue`] returns a run that was claimed but never started to the
//!   queue (`run.requeued`), at its old place.
//! * [`expire_leases`] ends every run whose lease ran out: `interrupted`
//!   ("worker lost") through the interrupt transaction of start-up
//!   reconciliation, or `canceled` when a person had asked it to stop.
//! * [`end_worker_leases`] does the same for a revoked worker's runs; it is
//!   called by [`workers::revoke`].
//!
//! The lease columns stay on the row after the run ends, so the history says
//! where a run ran. Every state change writes its event in the same
//! transaction. Renewing a lease and `last_seen` are bookkeeping, like a key's
//! `last_used`, and write none. Each call is safe to repeat: a repeated
//! `started`, `finish`, `requeue` or cancel request finds the state it left
//! and changes nothing; the HTTP layer adds request ids on top.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::{self, Principal, Role, Scope};
use crate::projects::{conflict, emit_as, invalid, not_found};
use crate::run_continue;
use crate::runs::{
    self, CONTEXT_FREE, Lease, NOT_HELD_AND_AGENT_FREE, Outcome, Promotion, RunStatus,
};
use crate::workers::{self, Settings};

/// A worker that polled within this long is online.
pub const ONLINE_WITHIN_MS: i64 = 30_000;

/// The error of a run whose worker stopped renewing its lease.
pub const WORKER_LOST: &str = "worker lost";
/// The error of a run whose worker was revoked while it ran.
pub const WORKER_REVOKED: &str = "worker revoked";

/// A run a worker just claimed: the promotion (with the run key, shown once)
/// and the lease the worker must name in every report.
#[derive(Debug)]
pub struct Claimed {
    pub promotion: Promotion,
    pub lease_id: String,
    pub lease_until: i64,
}

/// One run a worker says it holds, with the lease it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub run_id: i64,
    pub lease_id: String,
}

/// The answer to a [`heartbeat`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Beat {
    /// Runs whose lease was renewed, until `lease_until`.
    pub renewed: Vec<i64>,
    pub lease_until: i64,
    /// Runs the worker no longer holds: it must stop them and report nothing
    /// more (the server already decided how they ended).
    pub abandon: Vec<i64>,
    /// Runs a person asked to stop: the worker stops them and reports the end.
    pub cancel: Vec<i64>,
}

/// The remote side of a run, as stored.
struct Remote {
    status: RunStatus,
    worker_id: Option<i64>,
    lease_id: Option<String>,
    lease_until: Option<i64>,
    cancel_requested: Option<i64>,
    cancel_requested_by: Option<i64>,
    stop: Option<ServerStop>,
}

fn remote(conn: &Connection, run_id: i64) -> Result<Remote, StoreError> {
    remote_if_exists(conn, run_id)?.ok_or_else(|| not_found("run"))
}

fn remote_if_exists(conn: &Connection, run_id: i64) -> Result<Option<Remote>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT status, worker_id, lease_id, lease_until, cancel_requested, cancel_requested_by,
                    stop_limit, stop_max, stop_observed
         FROM run WHERE id = ?1",
            [run_id],
            |row| {
                let limit: Option<String> = row.get(6)?;
                let stop = match limit.as_deref() {
                    Some("cost") => Some(StopLimit::Cost),
                    Some("transcript") => Some(StopLimit::Transcript),
                    _ => None,
                }
                .map(|limit| -> rusqlite::Result<ServerStop> {
                    Ok(ServerStop {
                        limit,
                        max: row.get::<_, Option<i64>>(7)?.unwrap_or_default(),
                        observed: row.get::<_, Option<i64>>(8)?.unwrap_or_default(),
                    })
                })
                .transpose()?;
                Ok(Remote {
                    status: row.get(0)?,
                    worker_id: row.get(1)?,
                    lease_id: row.get(2)?,
                    lease_until: row.get(3)?,
                    cancel_requested: row.get(4)?,
                    cancel_requested_by: row.get(5)?,
                    stop,
                })
            },
        )
        .optional()?)
}

/// Which limit made the server ask a worker to stop a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StopLimit {
    /// The cost the agent reported passed its `max_cost_micros`.
    Cost,
    /// The output the worker streamed passed the transcript size cap.
    Transcript,
}

impl StopLimit {
    fn as_str(self) -> &'static str {
        match self {
            StopLimit::Cost => "cost",
            StopLimit::Transcript => "transcript",
        }
    }
}

/// The server's own reason to stop a remote run. `max` and `observed` are
/// millionths of a dollar for `Cost`, bytes for `Transcript`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerStop {
    pub limit: StopLimit,
    pub max: i64,
    pub observed: i64,
}

impl ServerStop {
    /// What the run's error and the transcript's end marker say.
    pub fn text(&self) -> String {
        match self.limit {
            StopLimit::Cost => format!(
                "stopped by budget limit: reported cost ${:.4} is above the limit of ${:.4}",
                self.observed as f64 / 1e6,
                self.max as f64 / 1e6
            ),
            StopLimit::Transcript => format!(
                "stopped by the server: the output passed the transcript size cap of {} bytes",
                self.max
            ),
        }
    }

    /// The run ended canceled because of this stop: a cost stop is recorded
    /// as a budget stop, like a local run's, and both say why.
    fn apply(&self, outcome: &mut Outcome) {
        if self.limit == StopLimit::Cost {
            outcome.budget_stop = Some(runs::BudgetStop {
                limit: runs::BudgetLimit::Cost,
                max: self.max,
                observed: self.observed,
            });
        }
        outcome.error = Some(match outcome.error.take() {
            Some(error) => format!("{}; {error}", self.text()),
            None => self.text(),
        });
    }
}

impl Remote {
    fn held_by(&self, worker_id: i64, lease_id: &str) -> bool {
        self.worker_id == Some(worker_id) && self.lease_id.as_deref() == Some(lease_id)
    }

    fn expired(&self, now: i64) -> bool {
        self.lease_until.is_some_and(|until| until < now)
    }
}

fn live_worker(conn: &Connection, worker_id: i64) -> Result<workers::Worker, StoreError> {
    let worker = workers::get_worker(conn, worker_id)?;
    if worker.is_revoked() {
        return Err(conflict("the worker is revoked"));
    }
    Ok(worker)
}

fn lease_ms(settings: &Settings) -> i64 {
    i64::from(settings.lease_secs) * 1000
}

pub(crate) fn new_lease_id() -> Result<String, StoreError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Random)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn active_on(conn: &Connection, worker_id: i64, tool: Option<&str>) -> Result<i64, StoreError> {
    // A build of a team's base takes a slot like a run.
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM run r JOIN agent a ON a.id = r.agent_id
                 WHERE r.worker_id = ?1 AND r.status IN ('starting', 'running')
                   AND (?2 IS NULL OR a.tool = ?2))
              + (SELECT COUNT(*) FROM team_base_build b JOIN agent a ON a.id = b.agent_id
                 WHERE b.worker_id = ?1 AND b.state = 'running'
                   AND (?2 IS NULL OR a.tool = ?2))",
        params![worker_id, tool],
        |row| row.get(0),
    )?)
}

/// Whether the worker's settings let it take a run of this agent and project,
/// and it has a free slot overall and for the tool.
pub(crate) fn may_take(
    conn: &Connection,
    worker_id: i64,
    settings: &Settings,
    agent_id: i64,
    project: &str,
    tool: &str,
) -> Result<bool, StoreError> {
    // A copy is taken wherever the agent it was copied from is.
    let source: Option<i64> = conn.query_row(
        "SELECT shares_limits_of FROM agent WHERE id = ?1",
        [agent_id],
        |row| row.get(0),
    )?;
    let accepts =
        settings.agents.as_ref().is_none_or(|ids| {
            ids.contains(&agent_id) || source.is_some_and(|id| ids.contains(&id))
        }) && settings
            .projects
            .as_ref()
            .is_none_or(|keys| keys.iter().any(|k| k == project));
    if !accepts || active_on(conn, worker_id, None)? >= i64::from(settings.max_runs) {
        return Ok(false);
    }
    match settings.tool_runs.get(tool) {
        Some(limit) => Ok(active_on(conn, worker_id, Some(tool))? < i64::from(*limit)),
        None => Ok(true),
    }
}

/// How many more runs the worker may take now: none while it is paused or
/// revoked, else its `max_runs` less the runs it holds.
pub fn free_slots(conn: &Connection, worker_id: i64) -> Result<i64, StoreError> {
    if workers::get_worker(conn, worker_id)?.is_revoked() {
        return Ok(0);
    }
    let settings = workers::settings(conn, worker_id)?.settings;
    if !settings.enabled {
        return Ok(0);
    }
    Ok((i64::from(settings.max_runs) - active_on(conn, worker_id, None)?).max(0))
}

/// Whether a poll that is waiting should try again: a queued run of a
/// worker-placed agent whose tool this worker listed is waiting (the claim
/// then decides whether it may take it), or one of the runs the worker holds
/// changed (ended, lease gone or expired, a stop asked for). Reads only, so a
/// long poll costs the writer nothing while nothing happens.
pub fn worth_polling(
    conn: &Connection,
    now: i64,
    worker_id: i64,
    held: &[Held],
) -> Result<bool, StoreError> {
    for entry in held {
        let Some(run) = remote_if_exists(conn, entry.run_id)? else {
            return Ok(true);
        };
        if !run.status.is_active()
            || !run.held_by(worker_id, &entry.lease_id)
            || run.expired(now)
            || run.cancel_requested.is_some()
        {
            return Ok(true);
        }
    }
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM run q JOIN agent a ON a.id = q.agent_id
             WHERE q.status = 'queued' AND a.placement = 'worker'
               AND a.tool IN (SELECT name FROM worker_tools WHERE worker_id = ?1 AND status = 'ok'))",
        [worker_id],
        |row| row.get(0),
    )?)
}

/// Records whether the worker's program can start a run at a given revision,
/// as its polls say. Bookkeeping, like `last_seen`: no event.
pub fn record_start_support(
    tx: &Transaction<'_>,
    worker_id: i64,
    supported: bool,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE workers SET starts_at_revision = ?1 WHERE id = ?2 AND starts_at_revision <> ?1",
        params![supported, worker_id],
    )?;
    Ok(())
}

fn starts_at_revision(conn: &Connection, worker_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT starts_at_revision FROM workers WHERE id = ?1",
        [worker_id],
        |row| row.get(0),
    )?)
}

/// Whether the run, claimed by a worker with these settings, must start at a
/// revision: it gets a working copy and has earlier work to continue.
fn must_start_at_revision(
    conn: &Connection,
    settings: &Settings,
    run_id: i64,
    agent_id: i64,
    project: &str,
) -> Result<bool, StoreError> {
    let fixed_folder = crate::agents::agent_config(conn, agent_id)?
        .private
        .is_none_or(|private| private.work_dir.is_some());
    Ok(!fixed_folder
        && clone_address(conn, settings, project)?.is_some()
        && run_continue::will_continue(conn, run_id)?)
}

/// Claims the oldest queued run this worker may take and promotes it under a
/// new lease. `None` when there is none, when the worker is paused or when
/// it has no free slot.
///
/// A run qualifies when its agent is placed on a worker and has a tool the
/// worker reported working (not missing or broken), the worker's settings accept the agent and the project,
/// the worker has a free slot overall and for that tool, the agent is below
/// `max_concurrent`, its context is free and not tied to another worker, no
/// workflow or area hold keeps it back, and nothing makes it unstartable (a
/// disabled agent and the like; the scheduler cancels those). `Conflict` for
/// a revoked worker.
pub fn claim(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    boot_id: &str,
) -> Result<Option<Claimed>, StoreError> {
    live_worker(tx, worker_id)?;
    let settings = workers::settings(tx, worker_id)?.settings;
    if !settings.enabled {
        return Ok(None);
    }
    let waiting = runs::not_waiting(now);
    let candidates: Vec<(i64, i64, String, String, Option<i64>)> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT q.id, a.id, a.tool, p.key, q.context_id
             FROM run q JOIN agent a ON a.id = q.agent_id JOIN project p ON p.id = q.project_id
             WHERE q.status = 'queued' AND a.placement = 'worker'
               AND a.tool IN (SELECT name FROM worker_tools WHERE worker_id = ?1 AND status = 'ok')
               AND {CONTEXT_FREE} AND {NOT_HELD_AND_AGENT_FREE} AND {waiting}
             ORDER BY q.queued_at, q.id"
        ))?;
        let rows = stmt.query_map([worker_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    let can_start_at = starts_at_revision(tx, worker_id)?;
    for (run_id, agent_id, tool, project, context) in candidates {
        if session_worker(tx, context, agent_id, &project)?.is_some_and(|id| id != worker_id)
            || !may_take(tx, worker_id, &settings, agent_id, &project, &tool)?
        {
            continue;
        }
        // An older program would ignore the revision and start from the base.
        if !can_start_at && must_start_at_revision(tx, &settings, run_id, agent_id, &project)? {
            continue;
        }
        if runs::queued_problem(tx, run_id)?.is_some() || !runs::start_gates(tx, run_id)?.allowed()
        {
            continue;
        }
        let lease_id = new_lease_id()?;
        let lease_until = now.saturating_add(lease_ms(&settings));
        let clone_url = clone_address(tx, &settings, &project)?;
        let lease = Lease {
            worker_id,
            lease_id: &lease_id,
            lease_until,
            clone_url: clone_url.as_deref(),
            work_dir: settings.work_dir.as_deref(),
        };
        let promotion = runs::promote(tx, now, run_id, boot_id, None, Some(&lease))?;
        return Ok(Some(Claimed {
            promotion,
            lease_id,
            lease_until,
        }));
    }
    Ok(None)
}

/// Where this worker clones the project from: its own override, else the
/// project's `repo_url`. `None`: runs of the project get no working copy.
pub fn clone_address(
    conn: &Connection,
    settings: &Settings,
    project: &str,
) -> Result<Option<String>, StoreError> {
    if let Some(url) = settings.clone_urls.get(project) {
        return Ok(Some(url.clone()));
    }
    Ok(conn
        .query_row(
            "SELECT repo_url FROM project WHERE key = ?1",
            [project],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// Where a remote run's working copy is: the worker's name and the folder on
/// its machine. For people only (agents never learn folders).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteCopy {
    pub worker: String,
    pub folder: Option<String>,
}

/// The remote copy of a run that ran on a worker and has a working copy;
/// `None` for the server's own runs and runs without one.
pub fn remote_copy(conn: &Connection, run_id: i64) -> Result<Option<RemoteCopy>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT w.name, r.worktree_path FROM run r JOIN workers w ON w.id = r.worker_id
             WHERE r.id = ?1 AND r.worktree_state <> 'none'",
            [run_id],
            |row| {
                Ok(RemoteCopy {
                    worker: row.get(0)?,
                    folder: row.get(1)?,
                })
            },
        )
        .optional()?)
}

/// The working copy a worker made for a run it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MadeCopy {
    /// The folder on the worker's machine.
    pub path: String,
    /// The branch it started from and that branch's commit.
    pub base_ref: String,
    pub base_commit: String,
}

/// The worker polled: `last_seen` (and the address, when given) is updated,
/// and each run it lists is answered. A run still active under the lease it
/// names gets its lease renewed (and is listed under `cancel` when a person
/// asked to stop it); a run whose lease already ran out is ended here, as
/// [`expire_leases`] would; anything else (another lease, an ended run, a run
/// of another worker) is to be abandoned. `Conflict` for a revoked worker.
pub fn heartbeat(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    address: Option<&str>,
    held: &[Held],
) -> Result<Beat, StoreError> {
    live_worker(tx, worker_id)?;
    let address = address
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(|a| runs::clip(a, 100));
    tx.execute(
        "UPDATE workers SET last_seen = ?1, last_address = COALESCE(?2, last_address)
         WHERE id = ?3",
        params![now, address, worker_id],
    )?;
    let lease_until = now.saturating_add(lease_ms(&workers::settings(tx, worker_id)?.settings));
    let mut beat = Beat {
        lease_until,
        ..Beat::default()
    };
    for entry in held {
        let Some(run) = remote_if_exists(tx, entry.run_id)? else {
            beat.abandon.push(entry.run_id);
            continue;
        };
        if !run.status.is_active() || !run.held_by(worker_id, &entry.lease_id) {
            beat.abandon.push(entry.run_id);
            continue;
        }
        if run.expired(now) {
            expire_one(tx, now, entry.run_id)?;
            beat.abandon.push(entry.run_id);
            continue;
        }
        tx.execute(
            "UPDATE run SET lease_until = MAX(lease_until, ?1) WHERE id = ?2",
            params![lease_until, entry.run_id],
        )?;
        beat.renewed.push(entry.run_id);
        if run.cancel_requested.is_some() {
            beat.cancel.push(entry.run_id);
        }
    }
    Ok(beat)
}

/// The longest folder a worker may report.
const MAX_COPY_PATH_CHARS: usize = 1000;

fn check_copy(copy: &MadeCopy) -> Result<(), StoreError> {
    let one_line = |text: &str, max: usize| {
        !text.trim().is_empty()
            && text.chars().count() <= max
            && !text.chars().any(char::is_control)
    };
    if !one_line(&copy.path, MAX_COPY_PATH_CHARS) {
        return Err(invalid(format!(
            "the working copy's folder must be one line of at most {MAX_COPY_PATH_CHARS} characters"
        )));
    }
    if !one_line(&copy.base_ref, crate::projects::MAX_BRANCH_CHARS) {
        return Err(invalid(
            "the working copy's base branch is not a branch name",
        ));
    }
    let hex = copy.base_commit.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex || !(copy.base_commit.len() == 40 || copy.base_commit.len() == 64) {
        return Err(invalid(
            "the working copy's base commit must be a full commit id",
        ));
    }
    Ok(())
}

/// Checks that the worker holds the active run under `lease_id`, ending the
/// run first when its lease already ran out.
fn holding(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    run_id: i64,
    lease_id: &str,
) -> Result<Remote, StoreError> {
    let run = remote(tx, run_id)?;
    if !run.held_by(worker_id, lease_id) {
        return Err(conflict("the worker does not hold this run's lease"));
    }
    if run.status.is_active() && run.expired(now) {
        expire_one(tx, now, run_id)?;
        return Err(conflict("the run's lease ran out; the run has ended"));
    }
    Ok(run)
}

/// The worker started the run's process: `starting` to `running`
/// (`run.started`), the lease is renewed, and the run's context (if any) is
/// tied to this worker, where its saved session now lives. `false` when it
/// was already running (a repeat). `Conflict` when the worker does not hold
/// the lease or the run has ended: the worker must stop the process.
///
/// `copy` is the working copy the worker made, for a run that has one
/// planned: its folder on the worker and the base it started from are
/// recorded (and shown in `run.started`). It is ignored for a run without a
/// planned copy.
pub fn started(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    run_id: i64,
    lease_id: &str,
    pid: i64,
    copy: Option<&MadeCopy>,
) -> Result<bool, StoreError> {
    live_worker(tx, worker_id)?;
    if let Some(copy) = copy {
        check_copy(copy)?;
    }
    let run = holding(tx, now, worker_id, run_id, lease_id)?;
    match run.status {
        RunStatus::Running => return Ok(false),
        RunStatus::Starting => {}
        _ => return Err(conflict("the run has ended")),
    }
    if let Some(copy) = copy {
        tx.execute(
            "UPDATE run SET worktree_path = ?1 WHERE id = ?2 AND worktree_state = 'created'",
            params![copy.path, run_id],
        )?;
        runs::set_worktree_base(tx, run_id, &copy.base_ref, &copy.base_commit)?;
    }
    runs::mark_running_process(tx, now, run_id, pid, None)?;
    let lease = lease_ms(&workers::settings(tx, worker_id)?.settings);
    tx.execute(
        "UPDATE run SET lease_until = MAX(lease_until, ?1) WHERE id = ?2",
        params![now.saturating_add(lease), run_id],
    )?;
    tx.execute(
        "UPDATE agent_context SET worker_id = ?1
         WHERE id = (SELECT context_id FROM run WHERE id = ?2)",
        params![worker_id, run_id],
    )?;
    Ok(true)
}

/// The worker reports how the run ended; [`runs::finish_run`] does the rest
/// (status, outcome, key revoked, `run.finished`). A cancel a person asked for
/// is recorded with that person as the actor. `false`, changing nothing, when
/// the run had already ended (a repeat, or the lease ran out first: an ended
/// run is never taken back). `Conflict` when the run belongs to another
/// worker, or is active under another lease.
pub fn finish(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    run_id: i64,
    lease_id: &str,
    outcome: Outcome,
) -> Result<bool, StoreError> {
    let run = remote(tx, run_id)?;
    if run.worker_id != Some(worker_id) {
        return Err(conflict("the run is not this worker's"));
    }
    if !run.status.is_active() {
        return Ok(false);
    }
    let run = holding(tx, now, worker_id, run_id, lease_id)?;
    let mut outcome = outcome;
    let actor = if outcome.status == RunStatus::Canceled {
        if let Some(stop) = &run.stop {
            stop.apply(&mut outcome);
        }
        run.cancel_requested_by
    } else {
        None
    };
    runs::finish_run(tx, now, actor, run_id, outcome)
}

/// Where a remote run's streamed output stands, for the worker that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputAt {
    /// Bytes of the worker's output already appended to the transcript.
    pub offset: i64,
    /// The transcript file's length right after they were (0: no output yet).
    pub file_bytes: i64,
    /// When the process started (`run.started`), milliseconds.
    pub started: Option<i64>,
    pub agent_id: i64,
}

fn output_of(conn: &Connection, run_id: i64) -> Result<OutputAt, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(output_offset, 0), COALESCE(output_file_bytes, 0), started, agent_id
         FROM run WHERE id = ?1",
        [run_id],
        |row| {
            Ok(OutputAt {
                offset: row.get(0)?,
                file_bytes: row.get(1)?,
                started: row.get(2)?,
                agent_id: row.get(3)?,
            })
        },
    )?)
}

/// Checks that the worker may stream output for the run now: it holds the
/// lease and the run is `running` (output comes after `started`). `Conflict`
/// otherwise, and for a revoked worker; a run whose lease already ran out is
/// ended first, like [`started`] does.
pub fn output_at(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    run_id: i64,
    lease_id: &str,
) -> Result<OutputAt, StoreError> {
    live_worker(tx, worker_id)?;
    let run = holding(tx, now, worker_id, run_id, lease_id)?;
    match run.status {
        RunStatus::Running => output_of(tx, run_id),
        RunStatus::Starting => Err(conflict(
            "the run has not started; report started before its output",
        )),
        _ => Err(conflict("the run has ended")),
    }
}

/// Whether the worker holds the active run under `lease_id`, as far as a read
/// can tell (a lease that ran out is not ended here).
pub fn holds(
    conn: &Connection,
    now: i64,
    worker_id: i64,
    run_id: i64,
    lease_id: &str,
) -> Result<bool, StoreError> {
    Ok(remote_if_exists(conn, run_id)?.is_some_and(|run| {
        run.status.is_active() && run.held_by(worker_id, lease_id) && !run.expired(now)
    }))
}

/// Where the transcript of a run that streamed output stands, whoever holds
/// it: `None` when no output was ever recorded.
pub fn recorded_output(conn: &Connection, run_id: i64) -> Result<Option<OutputAt>, StoreError> {
    let streamed: bool = conn.query_row(
        "SELECT output_offset IS NOT NULL FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    if !streamed {
        return Ok(None);
    }
    output_of(conn, run_id).map(Some)
}

/// Records that the worker's output up to `offset` is in the transcript,
/// whose file is `file_bytes` long now (synced before this is called). An
/// offset never goes back: a smaller one changes nothing (`false`).
/// Bookkeeping, like a lease renewal: no event. Same checks as
/// [`output_at`].
pub fn record_output(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    run_id: i64,
    lease_id: &str,
    offset: i64,
    file_bytes: i64,
) -> Result<bool, StoreError> {
    output_at(tx, now, worker_id, run_id, lease_id)?;
    if offset < 0 || file_bytes < 0 {
        return Err(invalid("an output offset is never negative"));
    }
    let changed = tx.execute(
        "UPDATE run SET output_offset = ?1, output_file_bytes = ?2
         WHERE id = ?3 AND COALESCE(output_offset, -1) < ?1",
        params![offset, file_bytes, run_id],
    )?;
    Ok(changed > 0)
}

/// The server asks the worker holding the run to stop it because of one of
/// its own limits: `cancel_requested` with no person, and the reason, which
/// the end of the run then reports. `false`, changing nothing, when a stop
/// was asked already (by a person or the server) or the run has ended.
pub fn request_stop(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    stop: ServerStop,
) -> Result<bool, StoreError> {
    let run = remote(tx, run_id)?;
    if !run.status.is_active() || run.cancel_requested.is_some() {
        return Ok(false);
    }
    let Some(worker_id) = run.worker_id else {
        return Err(conflict("the run is not on a worker"));
    };
    tx.execute(
        "UPDATE run SET cancel_requested = ?1, cancel_requested_by = NULL, stop_limit = ?2,
                        stop_max = ?3, stop_observed = ?4
         WHERE id = ?5",
        params![now, stop.limit.as_str(), stop.max, stop.observed, run_id],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(project_of(tx, run_id)?),
        "run",
        run_id,
        "run.cancel_requested",
        &json!({
            "worker_id": worker_id,
            "limit": stop.limit,
            "max": stop.max,
            "observed": stop.observed,
        }),
    )?;
    Ok(true)
}

/// Asks the worker holding the run to stop it (`run.cancel_requested`); the
/// next poll answer tells the worker. `false`, changing nothing, when it was
/// asked already or the run has ended. `Conflict` for a run no worker holds
/// (a queued run is canceled directly, a local run by the runner).
pub fn request_cancel(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    run_id: i64,
) -> Result<bool, StoreError> {
    let run = remote(tx, run_id)?;
    if !run.status.is_active() {
        return Ok(false);
    }
    let Some(worker_id) = run.worker_id else {
        return Err(conflict("the run is not on a worker"));
    };
    if run.cancel_requested.is_some() {
        return Ok(false);
    }
    tx.execute(
        "UPDATE run SET cancel_requested = ?1, cancel_requested_by = ?2 WHERE id = ?3",
        params![now, actor, run_id],
    )?;
    emit_as(
        tx,
        now,
        actor,
        Some(project_of(tx, run_id)?),
        "run",
        run_id,
        "run.cancel_requested",
        &json!({ "worker_id": worker_id }),
    )?;
    Ok(true)
}

fn project_of(conn: &Connection, run_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT project_id FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?)
}

/// Revokes the run's key as its agent's user, the way `finish_run` does.
fn revoke_run_key(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<(), StoreError> {
    let (key_id, user_id): (Option<i64>, i64) = tx.query_row(
        "SELECT r.key_id, a.user_id FROM run r JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if let Some(key_id) = key_id {
        let principal = Principal {
            user_id,
            role: Role::Agent,
            scope: Scope::Write,
        };
        auth::revoke_key(tx, now, &principal, key_id)?;
    }
    Ok(())
}

/// Returns a run the worker claimed but never started to the queue, at its
/// old place (`run.requeued`): the lease and the run key are dropped, so any
/// worker may claim it again. A run a person asked to stop ends `canceled`
/// instead. `false`, changing nothing, when the worker no longer holds it
/// (a repeat). `Conflict` when the run has started: it cannot go back.
pub fn requeue(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    run_id: i64,
    lease_id: &str,
    reason: &str,
) -> Result<bool, StoreError> {
    live_worker(tx, worker_id)?;
    let run = remote(tx, run_id)?;
    if !run.status.is_active() || !run.held_by(worker_id, lease_id) {
        return Ok(false);
    }
    if run.status != RunStatus::Starting {
        return Err(conflict(
            "the run has started; it cannot go back to the queue",
        ));
    }
    let reason = runs::clip(reason.trim(), 200);
    if run.cancel_requested.is_some() {
        let outcome = Outcome::new(RunStatus::Canceled).error(format!(
            "canceled before it started on the worker ({reason})"
        ));
        return runs::finish_run(tx, now, run.cancel_requested_by, run_id, outcome);
    }
    revoke_run_key(tx, now, run_id)?;
    tx.execute(
        "UPDATE run SET status = 'queued', key_id = NULL, worker_id = NULL, lease_id = NULL,
                        lease_until = NULL, branch = NULL, worktree_state = 'none',
                        worktree_path = NULL, worktree_repo = NULL, base_ref = NULL,
                        base_commit = NULL, continues_run = NULL, continue_note = NULL
         WHERE id = ?1 AND status = 'starting'",
        [run_id],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(project_of(tx, run_id)?),
        "run",
        run_id,
        "run.requeued",
        &json!({ "worker_id": worker_id, "reason": reason }),
    )?;
    Ok(true)
}

/// Ends one active remote run whose lease ran out.
fn expire_one(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<bool, StoreError> {
    let run = remote(tx, run_id)?;
    if !run.status.is_active() {
        return Ok(false);
    }
    if run.cancel_requested.is_some() {
        let mut outcome = Outcome::new(RunStatus::Canceled)
            .error("canceled; the worker did not confirm before its lease ran out");
        if let Some(stop) = &run.stop {
            stop.apply(&mut outcome);
        }
        // A local cancel settles its copy afterwards; nobody will for this one.
        outcome.worktree = Some(runs::WorktreeEnd::kept(
            false,
            0,
            0,
            Some("the worker did not report its working copy; it stays on the worker".into()),
        ));
        return runs::finish_run(tx, now, run.cancel_requested_by, run_id, outcome);
    }
    let name = worker_name(tx, run.worker_id)?;
    interrupt(
        tx,
        now,
        run_id,
        WORKER_LOST,
        &format!("its worker {name} stopped answering"),
    )
}

fn worker_name(conn: &Connection, worker_id: Option<i64>) -> Result<String, StoreError> {
    let Some(id) = worker_id else {
        return Err(invalid("the run is not on a worker"));
    };
    Ok(workers::get_worker(conn, id)?.name)
}

/// The interrupt transaction of start-up reconciliation, for a remote run:
/// `interrupted`, key revoked, a comment and the card moved back.
fn interrupt(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    error: &str,
    cause: &str,
) -> Result<bool, StoreError> {
    let outcome = Outcome::new(RunStatus::Interrupted).error(error);
    if !runs::finish_run(tx, now, None, run_id, outcome)? {
        return Ok(false);
    }
    runs::explain_interruption(
        tx,
        now,
        run_id,
        cause,
        "The working copy stays on the worker.",
    )?;
    Ok(true)
}

/// Ends every active remote run whose lease ran out before `now`. Returns
/// the ids. A second call finds nothing to do.
pub fn expire_leases(tx: &Transaction<'_>, now: i64) -> Result<Vec<i64>, StoreError> {
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM run WHERE status IN ('starting', 'running')
               AND worker_id IS NOT NULL AND lease_until < ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([now], |row| row.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut done = Vec::new();
    for id in ids {
        if expire_one(tx, now, id)? {
            done.push(id);
        }
    }
    crate::remote_base_builds::expire(tx, now)?;
    Ok(done)
}

/// When the next lease runs out, if any run or base build is leased.
pub fn next_expiry(conn: &Connection) -> Result<Option<i64>, StoreError> {
    Ok(conn.query_row(
        "SELECT MIN(lease_until) FROM (
             SELECT lease_until FROM run
             WHERE status IN ('starting', 'running') AND worker_id IS NOT NULL
             UNION ALL
             SELECT lease_until FROM team_base_build
             WHERE state = 'running' AND worker_id IS NOT NULL)",
        [],
        |row| row.get(0),
    )?)
}

/// Every active run of a revoked worker ends `interrupted` ("worker
/// revoked"), its key revoked; called by [`workers::revoke`] in its
/// transaction. Returns the ids.
pub fn end_worker_leases(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
) -> Result<Vec<i64>, StoreError> {
    let (ids, name): (Vec<i64>, String) = {
        let mut stmt = tx.prepare(
            "SELECT id FROM run WHERE status IN ('starting', 'running') AND worker_id = ?1
             ORDER BY id",
        )?;
        let rows = stmt.query_map([worker_id], |row| row.get(0))?;
        (
            rows.collect::<Result<_, _>>()?,
            workers::get_worker(tx, worker_id)?.name,
        )
    };
    let mut done = Vec::new();
    for id in ids {
        if interrupt(
            tx,
            now,
            id,
            WORKER_REVOKED,
            &format!("its worker {name} was revoked"),
        )? {
            done.push(id);
        }
    }
    crate::remote_base_builds::end_worker(tx, now, worker_id)?;
    Ok(done)
}

/// At start-up: every leased run gets at least a full lease from `now`, so a
/// worker that could not reach the server while it was down has time to
/// report. Bookkeeping, no event.
pub(crate) fn extend_after_restart(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    let leased: Vec<(i64, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, worker_id FROM run
             WHERE status IN ('starting', 'running') AND worker_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (run_id, worker_id) in leased {
        let until = now.saturating_add(lease_ms(&workers::settings(tx, worker_id)?.settings));
        tx.execute(
            "UPDATE run SET lease_until = MAX(lease_until, ?1) WHERE id = ?2",
            params![until, run_id],
        )?;
    }
    crate::remote_base_builds::extend_after_restart(tx, now)
}

/// The worker a run of this context has to wait for: the one its session is
/// on. Not a gone worker's when the session is Aurora's own, because the run
/// then gets a new thread (see [`crate::threads`]).
fn session_worker(
    conn: &Connection,
    context: Option<i64>,
    agent_id: i64,
    project: &str,
) -> Result<Option<i64>, StoreError> {
    let Some(context) = context else {
        return Ok(None);
    };
    let found: Option<(Option<i64>, bool)> = conn
        .query_row(
            "SELECT worker_id, project_owned FROM agent_context WHERE id = ?1",
            [context],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((Some(worker), owned)) = found else {
        return Ok(None);
    };
    if owned && workers::gone(conn, worker, agent_id, project)?.is_some() {
        return Ok(None);
    }
    Ok(Some(worker))
}

/// Why a queued run of a worker-placed agent is not claimed, in words for the
/// queue view: `no online worker with codex`, `all workers with claude are
/// busy`, `worker PC paused`, and the like. A worker has a tool only when it
/// reported it working; a missing or broken one counts as none.
pub fn wait_reason(conn: &Connection, now: i64, run_id: i64) -> Result<String, StoreError> {
    let (agent_id, tool, project, context): (i64, Option<String>, String, Option<i64>) = conn
        .query_row(
            "SELECT a.id, a.tool, p.key, r.context_id
             FROM run r JOIN agent a ON a.id = r.agent_id JOIN project p ON p.id = r.project_id
             WHERE r.id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    let context_worker = session_worker(conn, context, agent_id, &project)?;
    let Some(tool) = tool else {
        return Ok("its agent names no tool".to_string());
    };
    let online = |worker: &workers::Worker| {
        worker
            .last_seen
            .is_some_and(|seen| now.saturating_sub(seen) <= ONLINE_WITHIN_MS)
    };
    if let Some(id) = context_worker {
        let worker = workers::get_worker(conn, id)?;
        if worker.is_revoked() {
            return Ok(format!(
                "its context's session is on worker {}, which was revoked",
                worker.name
            ));
        }
        if !online(&worker) {
            return Ok(format!(
                "its context's session is on worker {}, which is offline",
                worker.name
            ));
        }
    }
    let mut with_tool = Vec::new();
    for worker in workers::list_workers(conn)? {
        if worker.is_revoked() || context_worker.is_some_and(|id| id != worker.id) {
            continue;
        }
        let has: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM worker_tools
                 WHERE worker_id = ?1 AND name = ?2 AND status = 'ok')",
            params![worker.id, tool],
            |row| row.get(0),
        )?;
        if has {
            with_tool.push(worker);
        }
    }
    if with_tool.is_empty() {
        return Ok(format!("no worker has {tool}"));
    }
    let online: Vec<_> = with_tool.into_iter().filter(|w| online(w)).collect();
    if online.is_empty() {
        return Ok(format!("no online worker with {tool}"));
    }
    let mut enabled = Vec::new();
    let mut paused = Vec::new();
    for worker in online {
        let settings = workers::settings(conn, worker.id)?.settings;
        if settings.enabled {
            enabled.push((worker, settings));
        } else {
            paused.push(worker.name);
        }
    }
    if enabled.is_empty() {
        return Ok(match paused.as_slice() {
            [one] => format!("worker {one} paused"),
            many => format!("workers {} paused", many.join(", ")),
        });
    }
    let accepting: Vec<_> = enabled
        .into_iter()
        .filter(|(_, s)| {
            s.agents.as_ref().is_none_or(|ids| ids.contains(&agent_id))
                && s.projects
                    .as_ref()
                    .is_none_or(|keys| keys.iter().any(|k| k == &project))
        })
        .collect();
    if accepting.is_empty() {
        return Ok(format!(
            "no online worker with {tool} takes this agent in {project}"
        ));
    }
    let mut too_old = Vec::new();
    let mut busy = false;
    for (worker, settings) in &accepting {
        if !starts_at_revision(conn, worker.id)?
            && must_start_at_revision(conn, settings, run_id, agent_id, &project)?
        {
            too_old.push(worker.name.as_str());
        } else if may_take(conn, worker.id, settings, agent_id, &project, &tool)? {
            return Ok("waiting for a worker to claim it".to_string());
        } else {
            busy = true;
        }
    }
    if !busy && !too_old.is_empty() {
        return Ok(format!(
            "it continues the card's earlier work, which the aurora-worker on {} is too old \
             for: update it, or cancel this run and start a fresh one",
            too_old.join(", ")
        ));
    }
    Ok(format!("all workers with {tool} are busy"))
}
