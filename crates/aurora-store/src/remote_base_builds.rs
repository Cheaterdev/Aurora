//! A worker's side of a build of a team's base ([`crate::team_base_build`]),
//! which goes like a remote run: the build waits `queued`, [`claim`] gives it
//! to a worker under a lease that each poll renews ([`heartbeat`]), and the
//! worker reports [`started`], its output and [`finish`].
//!
//! A person who cancels, or a limit of the server's, ends the record at once;
//! the worker hears it in its next poll, stops the program and may still
//! report what it cost. A lease that runs out ends the build `interrupted`.
//! Only success changes the team's bases.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;

use crate::StoreError;
use crate::agents::{self, Agent};
use crate::projects::{self, conflict, invalid, not_found};
use crate::remote_runs::{self, ONLINE_WITHIN_MS, WORKER_LOST, WORKER_REVOKED};
use crate::runs::{self, Usage};
use crate::team_base_build::{self as builds, End};
use crate::teams::Named;
use crate::{team_base, workers};

const MAX_FOLDER_CHARS: usize = 1000;

/// A build a worker just claimed.
#[derive(Debug, Clone)]
pub struct Claimed {
    pub build_id: i64,
    pub lease_id: String,
    pub lease_until: i64,
    pub agent: Agent,
    pub team_user_id: i64,
    pub project_id: i64,
    pub project: String,
    /// The composed message, without where the checkout is.
    pub message: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub clone_url: String,
    pub base_branch: Option<String>,
}

/// One build a worker says it holds, with the lease it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub build_id: i64,
    pub lease_id: String,
}

/// What a poll says about the builds a worker holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Beat {
    /// Builds the server ended: stop them, then report what they cost.
    pub cancel_builds: Vec<i64>,
    /// Builds the worker no longer holds: stop them and report nothing.
    pub abandon_builds: Vec<i64>,
}

struct Row {
    state: String,
    worker_id: Option<i64>,
    lease_id: Option<String>,
    lease_until: Option<i64>,
}

fn row(conn: &Connection, id: i64) -> Result<Option<Row>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT state, worker_id, lease_id, lease_until FROM team_base_build WHERE id = ?1",
            [id],
            |row| {
                Ok(Row {
                    state: row.get(0)?,
                    worker_id: row.get(1)?,
                    lease_id: row.get(2)?,
                    lease_until: row.get(3)?,
                })
            },
        )
        .optional()?)
}

impl Row {
    fn held_by(&self, worker_id: i64, lease_id: &str) -> bool {
        self.worker_id == Some(worker_id) && self.lease_id.as_deref() == Some(lease_id)
    }

    fn expired(&self, now: i64) -> bool {
        self.state == "running" && self.lease_until.is_some_and(|until| until < now)
    }

    /// Ended by a person or a limit while its program may still be going.
    fn stopped(&self) -> bool {
        matches!(self.state.as_str(), "canceled" | "failed")
    }
}

fn lease_ms(conn: &Connection, worker_id: i64) -> Result<i64, StoreError> {
    Ok(i64::from(workers::settings(conn, worker_id)?.settings.lease_secs) * 1000)
}

fn live_worker(conn: &Connection, worker_id: i64) -> Result<(), StoreError> {
    if workers::get_worker(conn, worker_id)?.is_revoked() {
        return Err(conflict("the worker is revoked"));
    }
    Ok(())
}

/// Records whether the worker's program can build a base, as its polls say.
/// Bookkeeping: no event.
pub fn record_support(
    tx: &Transaction<'_>,
    worker_id: i64,
    supported: bool,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE workers SET builds_bases = ?1 WHERE id = ?2 AND builds_bases <> ?1",
        params![supported, worker_id],
    )?;
    Ok(())
}

fn supports(conn: &Connection, worker_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT builds_bases FROM workers WHERE id = ?1",
        [worker_id],
        |row| row.get(0),
    )?)
}

/// Whether any worker could clone the project.
pub(crate) fn has_clone_address(conn: &Connection, project: &str) -> Result<bool, StoreError> {
    if projects::get_project(conn, project)?.repo_url.is_some() {
        return Ok(true);
    }
    for worker in workers::list_workers(conn)? {
        if !worker.is_revoked()
            && workers::settings(conn, worker.id)?
                .settings
                .clone_urls
                .contains_key(project)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Gives the worker the oldest queued build it may take. `None` when there is
/// none, when its program cannot build, or when it is paused or full.
pub fn claim(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
) -> Result<Option<Claimed>, StoreError> {
    live_worker(tx, worker_id)?;
    let settings = workers::settings(tx, worker_id)?.settings;
    if !settings.enabled || !supports(tx, worker_id)? {
        return Ok(None);
    }
    let waiting: Vec<(i64, i64, i64, i64, String, String)> = tx
        .prepare(
            "SELECT b.id, b.agent_id, b.team_user_id, b.project_id, p.key, a.tool
             FROM team_base_build b JOIN agent a ON a.id = b.agent_id
             JOIN project p ON p.id = b.project_id
             WHERE b.state = 'queued' AND a.placement = 'worker' AND a.enabled = 1
               AND a.tool IN (SELECT name FROM worker_tools WHERE worker_id = ?1 AND status = 'ok')
             ORDER BY b.id",
        )?
        .query_map([worker_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    for (build_id, agent_id, team_user_id, project_id, project, tool) in waiting {
        if !runs::agent_has_room(tx, agent_id)?
            || !remote_runs::may_take(tx, worker_id, &settings, agent_id, &project, &tool)?
        {
            continue;
        }
        let Some(clone_url) = remote_runs::clone_address(tx, &settings, &project)? else {
            continue;
        };
        let lease_id = remote_runs::new_lease_id()?;
        let lease_until = now.saturating_add(i64::from(settings.lease_secs) * 1000);
        tx.execute(
            "UPDATE team_base_build SET state = 'running', worker_id = ?2, lease_id = ?3,
                 lease_until = ?4, claimed_at = ?5 WHERE id = ?1",
            params![build_id, worker_id, lease_id, lease_until, now],
        )?;
        builds::emit(tx, now, None, build_id, "team.base_build_claimed")?;
        let target = team_base::target(tx, &project, &Named::Id(team_user_id))?;
        let message = tx.query_row(
            "SELECT message FROM team_base_build WHERE id = ?1",
            [build_id],
            |row| row.get(0),
        )?;
        return Ok(Some(Claimed {
            build_id,
            lease_id,
            lease_until,
            agent: agents::agent_config(tx, agent_id)?,
            team_user_id,
            project_id,
            message,
            model: builds::agreed(tx, &target, "model")?,
            effort: builds::agreed(tx, &target, "effort")?,
            clone_url,
            base_branch: projects::get_project(tx, &project)?.base_branch,
            project,
        }));
    }
    Ok(None)
}

/// Renews the leases of the builds the worker lists and says which to stop.
/// Call [`remote_runs::heartbeat`] first: it records that the worker is here.
pub fn heartbeat(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    held: &[Held],
) -> Result<Beat, StoreError> {
    live_worker(tx, worker_id)?;
    let lease_until = now.saturating_add(lease_ms(tx, worker_id)?);
    let mut beat = Beat::default();
    for entry in held {
        let id = entry.build_id;
        match row(tx, id)? {
            Some(build) if !build.held_by(worker_id, &entry.lease_id) => {
                beat.abandon_builds.push(id);
            }
            Some(build) if build.expired(now) => {
                expire_one(tx, now, id, worker_id)?;
                beat.abandon_builds.push(id);
            }
            Some(build) if build.state == "running" => {
                tx.execute(
                    "UPDATE team_base_build SET lease_until = MAX(lease_until, ?1) WHERE id = ?2",
                    params![lease_until, id],
                )?;
            }
            Some(build) if build.stopped() => beat.cancel_builds.push(id),
            _ => beat.abandon_builds.push(id),
        }
    }
    Ok(beat)
}

/// Whether a waiting poll should try again for the builds' sake; reads only.
pub fn worth_polling(
    conn: &Connection,
    now: i64,
    worker_id: i64,
    held: &[Held],
) -> Result<bool, StoreError> {
    for entry in held {
        let fine = row(conn, entry.build_id)?.is_some_and(|build| {
            build.state == "running"
                && build.held_by(worker_id, &entry.lease_id)
                && !build.expired(now)
        });
        if !fine {
            return Ok(true);
        }
    }
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM team_base_build b JOIN agent a ON a.id = b.agent_id
             JOIN workers w ON w.id = ?1
             WHERE b.state = 'queued' AND a.placement = 'worker' AND w.builds_bases = 1
               AND a.tool IN (SELECT name FROM worker_tools WHERE worker_id = ?1 AND status = 'ok'))",
        [worker_id],
        |row| row.get(0),
    )?)
}

/// The build, when the worker holds it under `lease_id` and it has not been
/// taken from it; a lease that ran out ends it first.
fn holding(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    id: i64,
    lease_id: &str,
) -> Result<Row, StoreError> {
    let build = row(tx, id)?.ok_or_else(|| not_found("build"))?;
    if !build.held_by(worker_id, lease_id) {
        return Err(conflict("the worker does not hold this build's lease"));
    }
    if build.expired(now) {
        expire_one(tx, now, id, worker_id)?;
        return Err(conflict("the build's lease ran out; the build has ended"));
    }
    Ok(build)
}

/// The worker started the program, on a checkout of `commit`, in `folder`,
/// where the session stays. `false` when the build is no longer running (the
/// worker is told to stop by its next poll).
pub fn started(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    id: i64,
    lease_id: &str,
    commit: &str,
    folder: &str,
) -> Result<bool, StoreError> {
    live_worker(tx, worker_id)?;
    if !(commit.len() == 40 || commit.len() == 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid("commit must be a full commit id"));
    }
    if folder.trim().is_empty()
        || folder.chars().count() > MAX_FOLDER_CHARS
        || folder.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "the folder must be one line of at most {MAX_FOLDER_CHARS} characters"
        )));
    }
    if holding(tx, now, worker_id, id, lease_id)?.state != "running" {
        return Ok(false);
    }
    tx.execute(
        "UPDATE team_base_build SET commit_id = ?2, folder = ?3 WHERE id = ?1",
        params![id, commit, folder],
    )?;
    Ok(true)
}

/// Where a build's streamed output stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputAt {
    pub offset: i64,
    /// The transcript file's length right after those bytes were written.
    pub file_bytes: i64,
    pub claimed_at: i64,
    pub agent_id: i64,
}

fn at(conn: &Connection, id: i64) -> Result<OutputAt, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(output_offset, 0), COALESCE(output_file_bytes, 0),
                COALESCE(claimed_at, started_at), agent_id
         FROM team_base_build WHERE id = ?1",
        [id],
        |row| {
            Ok(OutputAt {
                offset: row.get(0)?,
                file_bytes: row.get(1)?,
                claimed_at: row.get(2)?,
                agent_id: row.get(3)?,
            })
        },
    )?)
}

/// Checks that the worker may stream output now. A build that was stopped
/// still takes it, so what the program did stays readable.
pub fn output_at(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    id: i64,
    lease_id: &str,
) -> Result<OutputAt, StoreError> {
    live_worker(tx, worker_id)?;
    let build = holding(tx, now, worker_id, id, lease_id)?;
    if build.state != "running" && !build.stopped() {
        return Err(conflict("the build has ended"));
    }
    at(tx, id)
}

/// Records that the output up to `offset` is in the transcript.
pub fn record_output(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    id: i64,
    lease_id: &str,
    offset: i64,
    file_bytes: i64,
) -> Result<(), StoreError> {
    output_at(tx, now, worker_id, id, lease_id)?;
    tx.execute(
        "UPDATE team_base_build SET output_offset = ?1, output_file_bytes = ?2
         WHERE id = ?3 AND COALESCE(output_offset, -1) < ?1",
        params![offset, file_bytes, id],
    )?;
    Ok(())
}

/// The reported cost passed the team's limit: the build fails now.
pub fn over_budget(
    tx: &Transaction<'_>,
    now: i64,
    id: i64,
    observed: i64,
) -> Result<(), StoreError> {
    let why = format!(
        "stopped by budget limit: reported cost ${:.4}",
        observed as f64 / 1e6
    );
    builds::close(tx, now, None, id, "failed", Some(&why)).map(drop)
}

/// What the transcript of a finishing build holds, when the worker holds the
/// build.
pub fn recorded_output(
    conn: &Connection,
    worker_id: i64,
    id: i64,
    lease_id: &str,
) -> Result<Option<OutputAt>, StoreError> {
    match row(conn, id)? {
        Some(build) if build.held_by(worker_id, lease_id) => at(conn, id).map(Some),
        _ => Ok(None),
    }
}

/// What the finishing worker's build was made with.
pub fn agent_and_folder(conn: &Connection, id: i64) -> Result<(Agent, Option<String>), StoreError> {
    let (agent_id, folder): (i64, Option<String>) = conn
        .query_row(
            "SELECT agent_id, folder FROM team_base_build WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| not_found("build"))?;
    Ok((agents::agent_config(conn, agent_id)?, folder))
}

/// The worker reports how the program ended. `false` when the build had
/// already ended: only what it cost is added.
#[allow(clippy::too_many_arguments)]
pub fn finish(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    id: i64,
    lease_id: &str,
    end: End,
    usage: Option<Usage>,
    exit_code: Option<i64>,
) -> Result<bool, StoreError> {
    let build = holding(tx, now, worker_id, id, lease_id)?;
    builds::finish(tx, now, id, end, usage, exit_code)?;
    Ok(build.state == "running")
}

fn expire_one(tx: &Transaction<'_>, now: i64, id: i64, worker_id: i64) -> Result<(), StoreError> {
    let name = workers::get_worker(tx, worker_id)?.name;
    let why = format!("{WORKER_LOST}: its worker {name} stopped answering");
    builds::close(tx, now, None, id, "interrupted", Some(&why)).map(drop)
}

fn leased(conn: &Connection) -> Result<Vec<(i64, i64, i64)>, StoreError> {
    Ok(conn
        .prepare(
            "SELECT id, worker_id, lease_until FROM team_base_build
             WHERE state = 'running' AND worker_id IS NOT NULL ORDER BY id",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?)
}

/// Ends the builds whose lease ran out before `now`.
pub(crate) fn expire(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    for (id, worker_id, until) in leased(tx)? {
        if until < now {
            expire_one(tx, now, id, worker_id)?;
        }
    }
    Ok(())
}

/// Ends the builds of a worker that is being revoked.
pub(crate) fn end_worker(tx: &Transaction<'_>, now: i64, worker_id: i64) -> Result<(), StoreError> {
    let name = workers::get_worker(tx, worker_id)?.name;
    let why = format!("{WORKER_REVOKED}: its worker {name} was removed");
    for (id, holder, _) in leased(tx)? {
        if holder == worker_id {
            builds::close(tx, now, None, id, "interrupted", Some(&why))?;
        }
    }
    Ok(())
}

/// At start-up: each leased build gets a full lease from `now`.
pub(crate) fn extend_after_restart(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    for (id, worker_id, _) in leased(tx)? {
        let until = now.saturating_add(lease_ms(tx, worker_id)?);
        tx.execute(
            "UPDATE team_base_build SET lease_until = MAX(lease_until, ?1) WHERE id = ?2",
            params![until, id],
        )?;
    }
    Ok(())
}

/// Why a queued build is not claimed, in words for the person who started it.
pub(crate) fn waiting(conn: &Connection, now: i64, id: i64) -> Result<String, StoreError> {
    let (agent_id, tool, placement, enabled, project): (i64, Option<String>, String, bool, String) =
        conn.query_row(
            "SELECT a.id, a.tool, a.placement, a.enabled, p.key
             FROM team_base_build b JOIN agent a ON a.id = b.agent_id
             JOIN project p ON p.id = b.project_id WHERE b.id = ?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
    if !enabled {
        return Ok("the team is turned off".into());
    }
    if placement != agents::PLACEMENT_WORKER {
        return Ok("the team no longer runs on a worker; cancel this build".into());
    }
    let Some(tool) = tool else {
        return Ok("the team names no tool".into());
    };
    let mut online = Vec::new();
    for worker in workers::list_workers(conn)? {
        let has: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM worker_tools
                 WHERE worker_id = ?1 AND name = ?2 AND status = 'ok')",
            params![worker.id, tool],
            |row| row.get(0),
        )?;
        let here = worker
            .last_seen
            .is_some_and(|seen| now.saturating_sub(seen) <= ONLINE_WITHIN_MS);
        if has && here && !worker.is_revoked() {
            online.push(worker);
        }
    }
    if online.is_empty() {
        return Ok(format!("no online worker with {tool}"));
    }
    let mut too_old = Vec::new();
    let mut accepted = false;
    for worker in online {
        let settings = workers::settings(conn, worker.id)?.settings;
        let takes = settings.enabled
            && settings
                .agents
                .as_ref()
                .is_none_or(|ids| ids.contains(&agent_id))
            && settings
                .projects
                .as_ref()
                .is_none_or(|keys| keys.contains(&project));
        if !takes || remote_runs::clone_address(conn, &settings, &project)?.is_none() {
            continue;
        }
        if !supports(conn, worker.id)? {
            too_old.push(worker.name);
            continue;
        }
        accepted = true;
        if remote_runs::may_take(conn, worker.id, &settings, agent_id, &project, &tool)? {
            return Ok("waiting for a worker to claim it".into());
        }
    }
    Ok(if accepted {
        format!("all workers with {tool} are busy")
    } else if !too_old.is_empty() {
        format!(
            "the aurora-worker on {} is too old to build a base: update it",
            too_old.join(", ")
        )
    } else {
        format!("no online worker with {tool} takes this team in {project}")
    })
}
