//! A **build** of a team's base: one session of the agent program that reads the
//! project and ends with the map. A person starts it, never anything else. It
//! has no card, so it has a record of its own; the runner gives it the spawn,
//! limits, transcript, cost and cancel of a run.
//!
//! Success and the new waiting base are written in one transaction
//! ([`finish`]); every other end leaves the team's bases as they were.
//!
//! A team placed on a worker has its base built there: the record waits
//! `queued` until a worker claims it ([`crate::remote_base_builds`]).
//!
//! # Events
//!
//! Entity kind `team`, as in [`crate::team_base`]:
//!
//! * `team.base_build_started` `{build}`
//! * `team.base_build_claimed` `{build, state}`
//! * `team.base_build_ended` `{build, state}`

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::agents::{self, Agent};
use crate::auth::{Principal, Role, Scope};
use crate::projects::{self, conflict, emit_as, invalid};
use crate::runs::{self, Limits, Usage};
use crate::team_base::{self, Engine, NewBase, Target};
use crate::teams::{Member, Named};

/// Where a base built by the server itself is.
pub const LOCAL_COMPUTER: &str = "this computer";
const MAX_REASON_CHARS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Build {
    pub id: i64,
    /// `queued` (for a worker), `running`, `succeeded`, `failed`, `canceled`
    /// or `interrupted`.
    pub state: String,
    /// The worker that claimed it; `None` for this computer.
    pub worker: Option<String>,
    /// Why a queued build has not been claimed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    /// Why it did not succeed.
    pub reason: Option<String>,
    pub commit: Option<String>,
    /// The size of the session's context when it ended.
    pub tokens: Option<i64>,
    /// What the agent reported, in millionths of a dollar.
    pub cost_micros: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i64>,
    /// The base it made, waiting for approval.
    pub base_id: Option<i64>,
    pub started_by: Member,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

/// What the runner needs to carry a build out.
#[derive(Debug, Clone)]
pub struct Plan {
    pub agent: Agent,
    pub team_user_id: i64,
    pub project_id: i64,
    pub project: String,
    pub repo: String,
    pub base_branch: Option<String>,
    /// The composed message, without where the checkout is.
    pub message: String,
    /// The team's override on its areas, when they all agree.
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// A build a previous server left running.
#[derive(Debug, Clone, Copy)]
pub struct Leftover {
    pub id: i64,
    pub pid: Option<i64>,
    pub pid_started_at: Option<i64>,
}

/// How the process of a build ended.
#[derive(Debug, Clone)]
pub enum End {
    /// It exited well; the rest is what it reported.
    Done {
        session: Option<String>,
        map: Option<String>,
        tokens: Option<i64>,
        /// The folder the session was held in.
        folder: String,
    },
    Failed(String),
    Canceled(String),
    Interrupted(String),
}

const SELECT: &str = "SELECT b.id, b.state, b.reason, b.commit_id, b.tokens, b.cost_micros,
        b.input_tokens, b.output_tokens, b.duration_ms, b.exit_code, b.base_id, u.id, u.name,
        b.started_at, b.finished_at, w.name
     FROM team_base_build b JOIN user u ON u.id = b.started_by
     LEFT JOIN workers w ON w.id = b.worker_id";

fn build_row(row: &Row<'_>) -> rusqlite::Result<Build> {
    Ok(Build {
        id: row.get(0)?,
        state: row.get(1)?,
        reason: row.get(2)?,
        commit: row.get(3)?,
        tokens: row.get(4)?,
        cost_micros: row.get(5)?,
        input_tokens: row.get(6)?,
        output_tokens: row.get(7)?,
        duration_ms: row.get(8)?,
        exit_code: row.get(9)?,
        base_id: row.get(10)?,
        started_by: Member {
            user_id: row.get(11)?,
            name: row.get(12)?,
        },
        started_at: row.get(13)?,
        finished_at: row.get(14)?,
        worker: row.get(15)?,
        waiting: None,
    })
}

fn explained(conn: &Connection, mut build: Build) -> Result<Build, StoreError> {
    if build.state == "queued" {
        build.waiting = Some(crate::remote_base_builds::waiting(
            conn,
            crate::now_millis(),
            build.id,
        )?);
    }
    Ok(build)
}

pub(crate) fn by_id(conn: &Connection, id: i64) -> Result<Build, StoreError> {
    let build = conn.query_row(&format!("{SELECT} WHERE b.id = ?1"), [id], build_row)?;
    explained(conn, build)
}

/// The newest build of the team in the project.
pub(crate) fn latest(conn: &Connection, target: &Target) -> Result<Option<Build>, StoreError> {
    conn.query_row(
        &format!(
            "{SELECT} WHERE b.team_user_id = ?1 AND b.project_id = ?2
             ORDER BY b.id DESC LIMIT 1"
        ),
        [target.team.user_id, target.project_id],
        build_row,
    )
    .optional()?
    .map(|build| explained(conn, build))
    .transpose()
}

fn of_target(conn: &Connection, target: &Target, id: i64) -> Result<Build, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE b.id = ?1 AND b.team_user_id = ?2 AND b.project_id = ?3"),
        [id, target.team.user_id, target.project_id],
        build_row,
    )
    .optional()?
    .ok_or_else(|| projects::not_found("build"))
    .and_then(|build| explained(conn, build))
}

pub fn get(
    conn: &Connection,
    actor: &Principal,
    project: &str,
    team: &Named,
    id: i64,
) -> Result<Build, StoreError> {
    team_base::require_person(actor)?;
    of_target(conn, &team_base::target(conn, project, team)?, id)
}

pub(crate) fn emit(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    id: i64,
    kind: &str,
) -> Result<(), StoreError> {
    let (team, project, state): (i64, i64, String) = tx.query_row(
        "SELECT team_user_id, project_id, state FROM team_base_build WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    emit_as(
        tx,
        now,
        actor,
        Some(project),
        "team",
        team,
        kind,
        &json!({ "build": id, "state": state }),
    )
}

/// Records a new build. Refuses with what to do when it cannot be done.
/// Whether the team's program can be built from at all is for the caller,
/// which knows the program adapters, to refuse in the same transaction. The
/// plan is `None` when a worker is to build it: the record waits `queued`.
pub fn begin(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    team: &Named,
    boot_id: &str,
    limits: &Limits,
) -> Result<(Build, Option<Plan>), StoreError> {
    team_base::require_person(actor)?;
    let message = team_base::message(tx, actor, project, team)?;
    let target = team_base::target(tx, project, team)?;
    let agent = agents::agent_config(tx, target.agent_id)?;
    if !agent.enabled {
        return Err(invalid("the team is turned off; turn it on first"));
    }
    let on_worker = agent.placement == agents::PLACEMENT_WORKER;
    let project_row = projects::get_project(tx, &target.project)?;
    let repo = project_row.repo_path.clone();
    if on_worker {
        if !crate::remote_base_builds::has_clone_address(tx, &target.project)? {
            return Err(invalid(
                "the project has no repository address for a worker to clone; set it in the \
                 project's settings first",
            ));
        }
    } else if repo.is_none() {
        return Err(invalid(
            "the project has no repository on this computer; set its repository path in the \
             project's settings first",
        ));
    }
    let running: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM team_base_build
         WHERE team_user_id = ?1 AND project_id = ?2 AND state IN ('queued', 'running'))",
        [target.team.user_id, target.project_id],
        |row| row.get(0),
    )?;
    if running {
        return Err(conflict(
            "a base of this team is already being built in this project; wait for it or cancel it",
        ));
    }
    // A worker's limits are its own, and are checked when it claims.
    if !on_worker && !runs::has_capacity(tx, now, target.agent_id, limits)? {
        return Err(conflict(
            "no run can start now: the limit of runs at once is reached; try again when one ends",
        ));
    }
    let engine = team_base::engine_of(tx, &target)?;
    tx.execute(
        "INSERT INTO team_base_build (team_user_id, project_id, agent_id, state, message,
             standing_mark, engine, boot_id, started_by, started_at, on_worker)
         VALUES (?1, ?2, ?3, ?10, ?4, ?5, ?6, ?7, ?8, ?9, ?11)",
        params![
            target.team.user_id,
            target.project_id,
            target.agent_id,
            message.text,
            message.mark,
            serde_json::to_string(&engine)?,
            boot_id,
            actor.user_id,
            now,
            if on_worker { "queued" } else { "running" },
            on_worker
        ],
    )?;
    let id = tx.last_insert_rowid();
    emit(tx, now, Some(actor.user_id), id, "team.base_build_started")?;
    let plan = match repo {
        Some(repo) if !on_worker => Some(Plan {
            model: agreed(tx, &target, "model")?,
            effort: agreed(tx, &target, "effort")?,
            agent,
            team_user_id: target.team.user_id,
            project_id: target.project_id,
            project: target.project,
            repo,
            base_branch: project_row.base_branch,
            message: message.text,
        }),
        _ => None,
    };
    Ok((by_id(tx, id)?, plan))
}

/// The team's override on its areas (`column`), when they all agree.
pub(crate) fn agreed(
    conn: &Connection,
    target: &Target,
    column: &str,
) -> Result<Option<String>, StoreError> {
    let mut values = team_base::overrides(conn, target, column)?;
    Ok((values.len() == 1).then(|| values.remove(0)))
}

pub fn set_commit(tx: &Transaction<'_>, id: i64, commit: &str) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE team_base_build SET commit_id = ?2 WHERE id = ?1",
        params![id, commit],
    )?;
    Ok(())
}

/// Notes the build's process; `false` when the build is no longer running, so
/// the process is to be ended.
pub fn set_process(
    tx: &Transaction<'_>,
    id: i64,
    pid: i64,
    started_at: Option<i64>,
) -> Result<bool, StoreError> {
    Ok(tx.execute(
        "UPDATE team_base_build SET pid = ?2, pid_started_at = ?3
         WHERE id = ?1 AND state = 'running'",
        params![id, pid, started_at],
    )? == 1)
}

pub(crate) fn close(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    id: i64,
    state: &str,
    reason: Option<&str>,
) -> Result<bool, StoreError> {
    let reason: Option<String> = reason.map(|text| text.chars().take(MAX_REASON_CHARS).collect());
    let closed = tx.execute(
        "UPDATE team_base_build SET state = ?2, reason = ?3, finished_at = ?4
         WHERE id = ?1 AND state IN ('queued', 'running')",
        params![id, state, reason, now],
    )? == 1;
    if closed {
        emit(tx, now, actor, id, "team.base_build_ended")?;
    }
    Ok(closed)
}

/// A person cancels a build; one that already ended stays as it is.
pub fn cancel(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    team: &Named,
    id: i64,
) -> Result<Build, StoreError> {
    team_base::require_person(actor)?;
    let target = team_base::target(tx, project, team)?;
    of_target(tx, &target, id)?;
    close(
        tx,
        now,
        Some(actor.user_id),
        id,
        "canceled",
        Some("canceled by a person"),
    )?;
    by_id(tx, id)
}

/// Ends the builds of a team that stops being one.
pub(crate) fn forget(tx: &Transaction<'_>, now: i64, team_user_id: i64) -> Result<(), StoreError> {
    let ids: Vec<i64> = tx
        .prepare(
            "SELECT id FROM team_base_build
             WHERE team_user_id = ?1 AND state IN ('queued', 'running')",
        )?
        .query_map([team_user_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for id in ids {
        close(tx, now, None, id, "canceled", Some("the team was removed"))?;
    }
    Ok(())
}

/// What the process reported is kept however the build ended. A build that is
/// no longer running (canceled) keeps only that. A successful one stores the
/// base as waiting; one that fails any check says why and stores none.
pub fn finish(
    tx: &Transaction<'_>,
    now: i64,
    id: i64,
    end: End,
    usage: Option<Usage>,
    exit_code: Option<i64>,
) -> Result<(), StoreError> {
    let usage = usage.unwrap_or_default();
    tx.execute(
        "UPDATE team_base_build SET cost_micros = ?2, input_tokens = ?3, output_tokens = ?4,
             duration_ms = ?5, exit_code = ?6 WHERE id = ?1",
        params![
            id,
            usage.cost_micros,
            usage.input_tokens,
            usage.output_tokens,
            usage.duration_ms,
            exit_code
        ],
    )?;
    if by_id(tx, id)?.state != "running" {
        return Ok(());
    }
    let (session, map, tokens, folder) = match end {
        End::Done {
            session,
            map,
            tokens,
            folder,
        } => (session, map, tokens, folder),
        End::Failed(why) => return close(tx, now, None, id, "failed", Some(&why)).map(drop),
        End::Canceled(why) => return close(tx, now, None, id, "canceled", Some(&why)).map(drop),
        End::Interrupted(why) => {
            return close(tx, now, None, id, "interrupted", Some(&why)).map(drop);
        }
    };
    tx.execute(
        "UPDATE team_base_build SET tokens = ?2 WHERE id = ?1",
        params![id, tokens],
    )?;
    match keep(tx, now, id, session, map, tokens, folder) {
        Ok(base_id) => {
            tx.execute(
                "UPDATE team_base_build SET base_id = ?2 WHERE id = ?1",
                params![id, base_id],
            )?;
            close(tx, now, None, id, "succeeded", None).map(drop)
        }
        // Every check comes before the first write of the base.
        Err(StoreError::Rejected(why)) => {
            close(tx, now, None, id, "failed", Some(&why.to_string())).map(drop)
        }
        Err(other) => Err(other),
    }
}

fn keep(
    tx: &Transaction<'_>,
    now: i64,
    id: i64,
    session: Option<String>,
    map: Option<String>,
    tokens: Option<i64>,
    folder: String,
) -> Result<i64, StoreError> {
    let Some(session) = session else {
        return Err(invalid(
            "the program reported no session id; the team's arguments need \
             --output-format stream-json",
        ));
    };
    let Some(map) = map.filter(|map| !map.trim().is_empty()) else {
        return Err(invalid("the session ended with an empty map"));
    };
    let cap = i64::from(crate::prompt::base::DEFAULT_TOKEN_CAP);
    let Some(tokens) = tokens else {
        return Err(invalid(
            "the program did not report the size of the session, so the cap cannot be checked",
        ));
    };
    if tokens > cap {
        return Err(invalid(format!(
            "the session grew to {tokens} tokens of context, over the cap of {cap}"
        )));
    }
    let (project, team, mark, engine, commit, user): (
        String,
        i64,
        String,
        String,
        Option<String>,
        i64,
    ) = tx.query_row(
        "SELECT p.key, b.team_user_id, b.standing_mark, b.engine, b.commit_id, b.started_by
         FROM team_base_build b JOIN project p ON p.id = b.project_id WHERE b.id = ?1",
        [id],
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
    )?;
    let (worker_id, computer): (Option<i64>, Option<String>) = tx.query_row(
        "SELECT w.id, w.name FROM team_base_build b
         LEFT JOIN workers w ON w.id = b.worker_id WHERE b.id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let computer = computer.unwrap_or_else(|| LOCAL_COMPUTER.to_string());
    let engine: Engine = serde_json::from_str(&engine)?;
    // A person started it; `store` refuses agents only.
    let actor = Principal {
        user_id: user,
        role: Role::Member,
        scope: Scope::Write,
    };
    let bases = team_base::store(
        tx,
        now,
        &actor,
        &project,
        &Named::Id(team),
        NewBase {
            session_ref: session.clone(),
            map,
            commit,
            standing_mark: mark,
            tokens,
            computer,
            worker_id,
            folder,
            engine,
        },
    )?;
    [bases.waiting, bases.in_use]
        .into_iter()
        .flatten()
        .find(|base| base.session_ref == session)
        .map(|base| base.id)
        .ok_or_else(|| invalid("the base was not stored"))
}

/// The builds a previous server left running.
pub fn leftovers(conn: &Connection, boot_id: &str) -> Result<Vec<Leftover>, StoreError> {
    Ok(conn
        .prepare(
            "SELECT id, pid, pid_started_at FROM team_base_build
             WHERE state = 'running' AND on_worker = 0 AND boot_id <> ?1 ORDER BY id",
        )?
        .query_map([boot_id], |row| {
            Ok(Leftover {
                id: row.get(0)?,
                pid: row.get(1)?,
                pid_started_at: row.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?)
}

/// Marks running builds interrupted: those of `boot_id` when this server stops
/// (`own`), those of every other boot when it starts.
pub fn interrupt(
    tx: &Transaction<'_>,
    now: i64,
    boot_id: &str,
    own: bool,
) -> Result<Vec<i64>, StoreError> {
    let ids: Vec<i64> = tx
        .prepare(
            "SELECT id FROM team_base_build
             WHERE state = 'running' AND on_worker = 0 AND (boot_id = ?1) = ?2 ORDER BY id",
        )?
        .query_map(params![boot_id, own], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for id in &ids {
        close(
            tx,
            now,
            None,
            *id,
            "interrupted",
            Some("the server stopped during the build"),
        )?;
    }
    Ok(ids)
}

/// The repository of the project a build was made for, and whether it is still
/// running.
pub fn checkout_of(conn: &Connection, id: i64) -> Result<Option<(String, bool)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT p.repo_path, b.state = 'running' FROM team_base_build b
             JOIN project p ON p.id = b.project_id
             WHERE b.id = ?1 AND p.repo_path IS NOT NULL",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}
