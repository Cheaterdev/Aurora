//! The **base** of an agent team in a project: one prepared session of the agent
//! program and the map of what the team owns, which later runs may start from.
//! One per team and project, covering every area the team owns there; a team
//! without an area can have one too, a team of people cannot.
//!
//! There are two slots: the base **in use** (a person approved it) and a newer
//! one **waiting** for approval. Only [`approve`] moves a base into use, since
//! the map is instructions an agent wrote. Everything here is for people.
//!
//! The session id is opaque: it is never serialized and never put in an event.
//!
//! A base belongs to the engine it was made with. [`Engine`] is taken when the
//! build starts; a later change of it makes the base unusable, which reading it
//! says.
//!
//! # Events
//!
//! Entity kind `team`, the team's user id as entity id, in the project:
//!
//! * `team.base_stored` `{base, commit, tokens, replaced}`
//! * `team.base_approved` `{base, replaced}`
//! * `team.base_dropped` `{base, slot}`

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::StoreError;
use crate::agents;
use crate::auth::{Principal, Role};
use crate::projects::{self, Rejection, conflict, emit_as, invalid};
use crate::prompt::base;
use crate::settings;
use crate::team_base_build::{self, Build};
use crate::teams::{self, Brief, Member, Named};
use crate::workers;

pub const MAX_SESSION_REF_CHARS: usize = 1000;
pub const MAX_MAP_CHARS: usize = 200_000;
/// For the commit, the mark, the computer and the folder.
const MAX_FACT_CHARS: usize = 1000;

/// Marks of what a team's runs are started with, one per part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Engine {
    program: String,
    arguments: String,
    model: String,
    effort: String,
    folder: String,
}

impl Engine {
    fn changed_since(&self, made: &Engine) -> Vec<&'static str> {
        [
            ("program", &self.program, &made.program),
            ("arguments", &self.arguments, &made.arguments),
            ("model", &self.model, &made.model),
            ("effort", &self.effort, &made.effort),
            ("folder", &self.folder, &made.folder),
        ]
        .into_iter()
        .filter(|(_, now, then)| now != then)
        .map(|(part, ..)| part)
        .collect()
    }
}

/// A base as its builder hands it over.
#[derive(Debug, Clone)]
pub struct NewBase {
    /// The agent program's session id.
    pub session_ref: String,
    pub map: String,
    /// `None` outside a repository.
    pub commit: Option<String>,
    /// The mark of the standing part it was told.
    pub standing_mark: String,
    pub tokens: i64,
    pub computer: String,
    /// The worker that holds the session; `None` for this computer.
    pub worker_id: Option<i64>,
    pub folder: String,
    /// [`engine`] as it was when the build started.
    pub engine: Engine,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Base {
    pub id: i64,
    #[serde(skip)]
    pub session_ref: String,
    pub map: String,
    pub commit: Option<String>,
    pub standing_mark: String,
    pub tokens: i64,
    pub computer: String,
    pub folder: String,
    pub made_by: Member,
    pub made_at: i64,
    pub approved_by: Option<Member>,
    pub approved_at: Option<i64>,
    /// Why it cannot be used; `None` when it can.
    pub unusable: Option<String>,
    /// Filled in by the server, which can ask git; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness: Option<Freshness>,
}

/// Whether what a base was told still holds. An out-of-date base stays usable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Freshness {
    pub out_of_date: bool,
    pub reasons: Vec<String>,
    /// Why the code could not be compared, when it could not.
    pub unchecked: Option<String>,
}

/// The server setting: how many commits touching the team's folders make a base
/// out of date when there are more of them.
pub const FAR_COMMITS_SETTING: &str = "team_base_far_commits";
pub const DEFAULT_FAR_COMMITS: u64 = 20;
pub const MAX_FAR_COMMITS: u64 = 1_000_000;

/// What a team's bases in a project are measured against now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Yardstick {
    /// The mark of the standing text composed now.
    pub mark: String,
    pub repo: Option<String>,
    pub base_branch: Option<String>,
    /// The folders of the team's areas; empty when any folder counts.
    pub folders: Vec<String>,
    pub far_commits: u64,
}

pub fn far_commits(conn: &Connection) -> Result<u64, StoreError> {
    Ok(settings::get(conn, FAR_COMMITS_SETTING)?
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_FAR_COMMITS))
}

pub fn yardstick(
    conn: &Connection,
    actor: &Principal,
    project: &str,
    team: &Named,
) -> Result<Yardstick, StoreError> {
    require_person(actor)?;
    let target = target(conn, project, team)?;
    let row = projects::get_project(conn, &target.project)?;
    Ok(Yardstick {
        mark: base::mark(&text_of(conn, &target)?),
        repo: row.repo_path,
        base_branch: row.base_branch,
        folders: base::own_folders(conn, target.project_id, target.team.user_id)?,
        far_commits: far_commits(conn)?,
    })
}

fn text_of(conn: &Connection, target: &Target) -> Result<String, StoreError> {
    let description: String = conn.query_row(
        "SELECT description FROM agent WHERE id = ?1",
        [target.agent_id],
        |row| row.get(0),
    )?;
    base::compose(
        conn,
        &projects::get_project(conn, &target.project)?,
        target.team.user_id,
        &target.team.name,
        &description,
        base::DEFAULT_TOKEN_CAP,
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bases {
    /// Project key.
    pub project: String,
    pub team: Brief,
    pub in_use: Option<Base>,
    pub waiting: Option<Base>,
    /// The newest build, going or ended.
    pub build: Option<Build>,
}

/// What a build of the team's base is told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    /// Project key.
    pub project: String,
    pub team: Brief,
    pub text: String,
    /// The `standing_mark` of a base told this text.
    pub mark: String,
    /// The tokens of context the whole session is told to stay within.
    pub token_cap: u32,
}

/// The agent team and project a call is about.
pub(crate) struct Target {
    pub(crate) team: Brief,
    pub(crate) agent_id: i64,
    pub(crate) project_id: i64,
    pub(crate) project: String,
}

pub(crate) fn require_person(actor: &Principal) -> Result<(), StoreError> {
    if actor.role == Role::Agent {
        return Err(Rejection::Forbidden(
            "a team's base is read, approved and dropped by people".into(),
        )
        .into());
    }
    Ok(())
}

pub(crate) fn target(conn: &Connection, project: &str, team: &Named) -> Result<Target, StoreError> {
    let project = projects::get_project(conn, project)?;
    let user_id = teams::find(conn, team)?;
    let agent_id: Option<i64> = conn
        .query_row(
            "SELECT id FROM agent WHERE user_id = ?1",
            [user_id],
            |row| row.get(0),
        )
        .optional()?;
    let (Some(agent_id), Some(team)) = (agent_id, teams::brief(conn, user_id)?) else {
        return Err(invalid("a team of people has no base"));
    };
    Ok(Target {
        team,
        agent_id,
        project_id: project.id,
        project: project.key,
    })
}

fn mark_of(value: &impl Serialize) -> String {
    format!("{:x}", Sha256::digest(json!(value).to_string().as_bytes()))
}

/// The team's own model or effort (`column`), which sit on its links to its
/// areas: every distinct value set.
pub(crate) fn overrides(
    conn: &Connection,
    target: &Target,
    column: &str,
) -> Result<Vec<String>, StoreError> {
    Ok(conn
        .prepare(&format!(
            "SELECT DISTINCT l.{column} FROM project_context_agent l
             JOIN project_context c ON c.id = l.context_id
             WHERE l.agent_id = ?1 AND c.project_id = ?2 AND c.team_user_id = ?3
               AND c.archived = 0 AND l.active = 1 AND l.{column} IS NOT NULL
             ORDER BY 1"
        ))?
        .query_map(
            params![target.agent_id, target.project_id, target.team.user_id],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn engine_of(conn: &Connection, target: &Target) -> Result<Engine, StoreError> {
    let agent = agents::agent_config(conn, target.agent_id)?;
    let Some(private) = agent.private else {
        return Err(StoreError::Panicked);
    };
    let worker_tool = (agent.placement == "worker").then_some(agent.tool);
    Ok(Engine {
        program: mark_of(&(&private.command, worker_tool)),
        arguments: mark_of(&private.args),
        model: mark_of(&(&private.model, overrides(conn, target, "model")?)),
        effort: mark_of(&overrides(conn, target, "effort")?),
        folder: mark_of(&private.work_dir),
    })
}

/// What the team's runs in the project are started with now.
pub fn engine(conn: &Connection, project: &str, team: &Named) -> Result<Engine, StoreError> {
    engine_of(conn, &target(conn, project, team)?)
}

const SELECT: &str = "SELECT b.id, b.session_ref, b.map, b.commit_id, b.standing_mark, b.tokens,
        b.computer, b.folder, m.id, m.name, b.made_at, a.id, a.name, b.approved_at, b.engine,
        b.worker_id
     FROM team_base b
     JOIN user m ON m.id = b.made_by
     LEFT JOIN user a ON a.id = b.approved_by
     WHERE b.team_user_id = ?1 AND b.project_id = ?2 AND b.slot = ?3";

fn base_row(row: &Row<'_>) -> rusqlite::Result<(Base, String, Option<i64>)> {
    let approved_by = match row.get::<_, Option<i64>>(11)? {
        Some(user_id) => Some(Member {
            user_id,
            name: row.get(12)?,
        }),
        None => None,
    };
    let base = Base {
        id: row.get(0)?,
        session_ref: row.get(1)?,
        map: row.get(2)?,
        commit: row.get(3)?,
        standing_mark: row.get(4)?,
        tokens: row.get(5)?,
        computer: row.get(6)?,
        folder: row.get(7)?,
        made_by: Member {
            user_id: row.get(8)?,
            name: row.get(9)?,
        },
        made_at: row.get(10)?,
        approved_by,
        approved_at: row.get(13)?,
        unusable: None,
        freshness: None,
    };
    Ok((base, row.get(14)?, row.get(15)?))
}

/// Why the machine holding a base's session is no longer the team's.
fn moved(
    conn: &Connection,
    target: &Target,
    base: &Base,
    worker_id: Option<i64>,
) -> Result<Option<String>, StoreError> {
    let on_worker =
        agents::agent_config(conn, target.agent_id)?.placement == agents::PLACEMENT_WORKER;
    let name = &base.computer;
    let why = match worker_id {
        None if on_worker => {
            Some("the team runs on a worker now, and this base was made on this computer".into())
        }
        None => None,
        Some(id) if workers::get_worker(conn, id)?.is_revoked() => Some(format!(
            "the worker {name}, which this base was made on, was removed"
        )),
        Some(_) if !on_worker => Some(format!(
            "the team runs on this computer now, and this base was made on worker {name}"
        )),
        Some(id) => {
            let settings = workers::settings(conn, id)?.settings;
            let takes = settings
                .agents
                .as_ref()
                .is_none_or(|ids| ids.contains(&target.agent_id))
                && settings
                    .projects
                    .as_ref()
                    .is_none_or(|keys| keys.contains(&target.project));
            (!takes).then(|| {
                format!("the worker {name} no longer takes this team's work in this project")
            })
        }
    };
    Ok(why.map(|why| format!("{why}; build a new one")))
}

fn slot(
    conn: &Connection,
    target: &Target,
    now: &Engine,
    slot: &str,
) -> Result<Option<Base>, StoreError> {
    let found = conn
        .query_row(
            SELECT,
            params![target.team.user_id, target.project_id, slot],
            base_row,
        )
        .optional()?;
    let Some((mut base, made, worker_id)) = found else {
        return Ok(None);
    };
    let changed = match serde_json::from_str::<Engine>(&made) {
        Ok(made) => now.changed_since(&made),
        Err(_) => vec!["record"],
    };
    base.unusable = moved(conn, target, &base, worker_id)?;
    if base.unusable.is_none() && !changed.is_empty() {
        base.unusable = Some(format!(
            "the team's engine changed since this base was made ({}); build a new one",
            changed.join(", ")
        ));
    }
    Ok(Some(base))
}

fn read(conn: &Connection, target: &Target) -> Result<Bases, StoreError> {
    let engine = engine_of(conn, target)?;
    Ok(Bases {
        project: target.project.clone(),
        team: target.team.clone(),
        in_use: slot(conn, target, &engine, "in_use")?,
        waiting: slot(conn, target, &engine, "waiting")?,
        build: team_base_build::latest(conn, target)?,
    })
}

/// What a new thread forks.
#[derive(Debug)]
pub(crate) struct ForkSource {
    pub session: String,
    pub commit: Option<String>,
    /// The standing mark the base was told.
    pub mark: String,
    /// The name of the base's folder, which each machine finds under its own.
    pub folder: String,
}

fn agent_target(
    conn: &Connection,
    agent_id: i64,
    project_id: i64,
) -> Result<Option<Target>, StoreError> {
    let (user, project): (i64, String) = conn.query_row(
        "SELECT a.user_id, p.key FROM agent a JOIN project p ON p.id = ?2 WHERE a.id = ?1",
        [agent_id, project_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(teams::brief(conn, user)?.map(|team| Target {
        team,
        agent_id,
        project_id,
        project,
    }))
}

/// The base a thread started by a run on `worker_id` forks: `None` when the
/// team has none in use, `Err` with why the one there is cannot be forked.
pub(crate) fn fork_source(
    conn: &Connection,
    agent_id: i64,
    project_id: i64,
    worker_id: Option<i64>,
) -> Result<Option<Result<ForkSource, String>>, StoreError> {
    let Some(target) = agent_target(conn, agent_id, project_id)? else {
        return Ok(None);
    };
    let engine = engine_of(conn, &target)?;
    let Some(base) = slot(conn, &target, &engine, "in_use")? else {
        return Ok(None);
    };
    if let Some(why) = base.unusable {
        return Ok(Some(Err(why)));
    }
    let made_on: Option<i64> = conn.query_row(
        "SELECT worker_id FROM team_base WHERE id = ?1",
        [base.id],
        |row| row.get(0),
    )?;
    if made_on != worker_id {
        return Ok(Some(Err(format!(
            "it was made on {}, and this run is on another computer",
            base.computer
        ))));
    }
    // Only a numbered folder is taken, as the worker takes it.
    let folder = base.folder.rsplit(['/', '\\']).next().unwrap_or_default();
    if folder.is_empty() || !folder.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
        return Ok(Some(Err("its folder is not one Aurora made".to_string())));
    }
    Ok(Some(Ok(ForkSource {
        folder: folder.to_string(),
        session: base.session_ref,
        commit: base.commit,
        mark: base.standing_mark,
    })))
}

/// The mark of the team's standing text composed now.
pub(crate) fn standing_mark(
    conn: &Connection,
    agent_id: i64,
    project_id: i64,
) -> Result<String, StoreError> {
    match agent_target(conn, agent_id, project_id)? {
        Some(target) => Ok(base::mark(&text_of(conn, &target)?)),
        None => Ok(String::new()),
    }
}

pub fn get(
    conn: &Connection,
    actor: &Principal,
    project: &str,
    team: &Named,
) -> Result<Bases, StoreError> {
    require_person(actor)?;
    read(conn, &target(conn, project, team)?)
}

fn require_project(conn: &Connection, target: &Target) -> Result<(), StoreError> {
    let allowed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent_project WHERE agent_id = ?1 AND project_id = ?2)",
        [target.agent_id, target.project_id],
        |row| row.get(0),
    )?;
    if !allowed {
        return Err(invalid("the team may not work in this project"));
    }
    Ok(())
}

pub fn message(
    conn: &Connection,
    actor: &Principal,
    project: &str,
    team: &Named,
) -> Result<Message, StoreError> {
    require_person(actor)?;
    let target = target(conn, project, team)?;
    require_project(conn, &target)?;
    let text = text_of(conn, &target)?;
    Ok(Message {
        project: target.project,
        mark: base::mark(&text),
        team: target.team,
        text,
        token_cap: base::DEFAULT_TOKEN_CAP,
    })
}

fn fact(name: &str, text: &str, max: usize) -> Result<(), StoreError> {
    if text.trim().is_empty() || text.chars().count() > max || text.contains('\0') {
        return Err(invalid(format!("{name} must be 1 to {max} characters")));
    }
    Ok(())
}

fn emit(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    target: &Target,
    kind: &str,
    payload: serde_json::Value,
) -> Result<(), StoreError> {
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(target.project_id),
        "team",
        target.team.user_id,
        kind,
        &payload,
    )
}

/// Puts a newly built base in the waiting slot, over an earlier one there. The
/// one in use stays. Storing what either slot already holds changes nothing.
pub fn store(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    team: &Named,
    new: NewBase,
) -> Result<Bases, StoreError> {
    require_person(actor)?;
    let target = target(tx, project, team)?;
    require_project(tx, &target)?;
    fact("session id", &new.session_ref, MAX_SESSION_REF_CHARS)?;
    fact("map", &new.map, MAX_MAP_CHARS)?;
    if let Some(commit) = &new.commit {
        fact("commit", commit, MAX_FACT_CHARS)?;
    }
    fact("standing mark", &new.standing_mark, MAX_FACT_CHARS)?;
    fact("computer", &new.computer, MAX_FACT_CHARS)?;
    fact("folder", &new.folder, MAX_FACT_CHARS)?;
    if new.tokens < 0 {
        return Err(invalid("tokens cannot be negative"));
    }

    let before = read(tx, &target)?;
    let held = [&before.in_use, &before.waiting]
        .into_iter()
        .flatten()
        .any(|base| {
            base.session_ref == new.session_ref && base.map == new.map && base.commit == new.commit
        });
    if held {
        return Ok(before);
    }
    tx.execute(
        "DELETE FROM team_base WHERE team_user_id = ?1 AND project_id = ?2 AND slot = 'waiting'",
        [target.team.user_id, target.project_id],
    )?;
    let engine = serde_json::to_string(&new.engine)?;
    tx.execute(
        "INSERT INTO team_base (team_user_id, project_id, slot, session_ref, map, commit_id,
             standing_mark, tokens, computer, folder, engine, made_by, made_at, worker_id)
         VALUES (?1, ?2, 'waiting', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            target.team.user_id,
            target.project_id,
            new.session_ref,
            new.map,
            new.commit,
            new.standing_mark,
            new.tokens,
            new.computer,
            new.folder,
            engine,
            actor.user_id,
            now,
            new.worker_id
        ],
    )?;
    let id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        &target,
        "team.base_stored",
        json!({
            "base": id,
            "commit": new.commit,
            "tokens": new.tokens,
            "replaced": before.waiting.map(|base| base.id),
        }),
    )?;
    read(tx, &target)
}

/// Takes the waiting base `id` into use, in place of the one there. Approving
/// the one already in use changes nothing. `Conflict` when `id` is neither, so
/// what was read is what is approved, and when it cannot be used.
pub fn approve(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    team: &Named,
    id: i64,
) -> Result<Bases, StoreError> {
    require_person(actor)?;
    let target = target(tx, project, team)?;
    let before = read(tx, &target)?;
    if before.in_use.as_ref().is_some_and(|base| base.id == id) {
        return Ok(before);
    }
    let Some(waiting) = before.waiting.filter(|base| base.id == id) else {
        return Err(conflict(
            "that base is not waiting for approval; read the team's base again",
        ));
    };
    if let Some(reason) = waiting.unusable {
        return Err(conflict(reason));
    }
    tx.execute(
        "DELETE FROM team_base WHERE team_user_id = ?1 AND project_id = ?2 AND slot = 'in_use'",
        [target.team.user_id, target.project_id],
    )?;
    tx.execute(
        "UPDATE team_base SET slot = 'in_use', approved_by = ?1, approved_at = ?2 WHERE id = ?3",
        params![actor.user_id, now, id],
    )?;
    emit(
        tx,
        now,
        actor,
        &target,
        "team.base_approved",
        json!({ "base": id, "replaced": before.in_use.map(|base| base.id) }),
    )?;
    read(tx, &target)
}

/// Drops the base `id`, in use or waiting. One already gone changes nothing.
pub fn drop_base(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    team: &Named,
    id: i64,
) -> Result<Bases, StoreError> {
    require_person(actor)?;
    let target = target(tx, project, team)?;
    let found: Option<String> = tx
        .query_row(
            "DELETE FROM team_base WHERE id = ?1 AND team_user_id = ?2 AND project_id = ?3
             RETURNING slot",
            [id, target.team.user_id, target.project_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(slot) = found {
        emit(
            tx,
            now,
            actor,
            &target,
            "team.base_dropped",
            json!({ "base": id, "slot": slot }),
        )?;
    }
    read(tx, &target)
}

/// Drops every base of a team that stops being one.
pub(crate) fn forget(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team_user_id: i64,
) -> Result<(), StoreError> {
    team_base_build::forget(tx, now, team_user_id)?;
    let gone = tx
        .prepare("DELETE FROM team_base WHERE team_user_id = ?1 RETURNING id, project_id, slot")?
        .query_map([team_user_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, project, slot) in gone {
        emit_as(
            tx,
            now,
            Some(actor.user_id),
            Some(project),
            "team",
            team_user_id,
            "team.base_dropped",
            &json!({ "base": id, "slot": slot }),
        )?;
    }
    Ok(())
}
