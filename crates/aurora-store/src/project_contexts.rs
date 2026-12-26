//! Project instructions, issue tags, and per-agent execution settings.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::StoreError;
use crate::agents::{self, Agent};
use crate::area_versions;
use crate::areas;
use crate::auth::{Principal, Role};
use crate::contexts;
use crate::projects::{Rejection, conflict, emit, get_project, invalid, not_found, refusal};

#[derive(Debug, Clone, Serialize)]
pub struct ProjectContext {
    pub id: i64,
    pub name: String,
    /// One line saying what the context owns; agents of the other contexts
    /// are told it too.
    pub owns: String,
    /// The text in force.
    pub instructions: String,
    /// The version of the instructions waiting for a person's approval (see
    /// `crate::area_versions`).
    pub pending_version: Option<i64>,
    pub revision: i64,
    pub archived: bool,
    /// Paths every task in the context touches (see `crate::areas`).
    pub paths: Vec<String>,
    /// Runs may change only `paths` (and the shared ones); see
    /// `crate::write_limit`.
    pub limit_paths: bool,
    /// The user of the team that owns this area (see `crate::teams`).
    pub team_user_id: Option<i64>,
    pub agents: Vec<ContextAgent>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContextAgent {
    pub agent_id: i64,
    pub user_id: i64,
    pub name: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub available: bool,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextInput {
    pub name: String,
    /// Absent keeps the stored line.
    #[serde(default)]
    pub owns: Option<String>,
    /// Absent keeps the stored text.
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub archived: bool,
    /// Absent keeps the stored paths.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// Absent keeps the stored switch; a new context starts with it on.
    #[serde(default)]
    pub limit_paths: Option<bool>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LinkInput {
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub unlink: bool,
}

pub struct SuggestedIssue {
    pub number: i64,
    pub title: String,
}

pub struct LegacySource {
    pub id: i64,
    pub name: String,
    pub agent_name: String,
    pub suggestions: Vec<SuggestedIssue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyImport {
    pub source_id: i64,
    pub name: String,
    #[serde(default)]
    pub issues: Vec<i64>,
}

pub fn can_manage(actor: &Principal) -> bool {
    actor.role == Role::Owner
}

fn require_manager(actor: &Principal) -> Result<(), StoreError> {
    if can_manage(actor) {
        Ok(())
    } else {
        Err(Rejection::Forbidden("managing project contexts requires the owner".into()).into())
    }
}

pub fn legacy_sources(
    conn: &Connection,
    project: &str,
    actor: &Principal,
) -> Result<Vec<LegacySource>, StoreError> {
    require_manager(actor)?;
    let project = get_project(conn, project)?;
    let mut stmt = conn.prepare(
        "SELECT c.id, c.name, a.id, u.name, a.context_mode FROM agent_context c
         JOIN agent a ON a.id = c.agent_id JOIN user u ON u.id = a.user_id
         JOIN agent_project ap ON ap.agent_id = a.id WHERE ap.project_id = ?1
         AND c.project_owned = 0 AND c.status = 'active' ORDER BY u.name, c.name",
    )?;
    let rows = stmt.query_map([project.id], |row| {
        Ok((
            row.get(0)?,
            row.get::<_, String>(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    rows.map(|row| {
        let (id, name, agent, agent_name, mode) = row?;
        let suggestions = contexts::suggested_tags(conn, project.id, agent, &mode, &name)?;
        Ok(LegacySource {
            id,
            name,
            agent_name,
            suggestions,
        })
    })
    .collect()
}

pub fn import_legacy(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    input: LegacyImport,
) -> Result<ProjectContext, StoreError> {
    require_manager(actor)?;
    let source = contexts::get_context(tx, actor, input.source_id)?;
    let agent = agents::agent_config(tx, source.agent_id)?;
    let project_record = get_project(tx, project)?;
    if source.status != "active" || !agent.projects.contains(&project_record.key) {
        return Err(invalid(
            "choose a legacy context from an agent registered for this project",
        ));
    }
    if !source.instructions_approved {
        return Err(invalid(
            "approve the legacy instructions before importing them",
        ));
    }
    let suggestions = contexts::suggested_tags(
        tx,
        project_record.id,
        agent.id,
        &agent.context_mode,
        &source.name,
    )?;
    if input.issues.len() > suggestions.len()
        || input
            .issues
            .iter()
            .any(|number| !suggestions.iter().any(|issue| issue.number == *number))
    {
        return Err(invalid(
            "the suggested issues changed; refresh and review them again",
        ));
    }
    let created = save(
        tx,
        now,
        actor,
        project,
        None,
        ContextInput {
            name: input.name,
            owns: None,
            instructions: Some(source.instructions),
            archived: false,
            paths: None,
            limit_paths: None,
        },
    )?;
    for number in input.issues {
        crate::issues::update_issue(
            tx,
            now,
            actor,
            project,
            number,
            crate::issues::IssuePatch {
                context_id: Some(Some(created.id)),
                ..Default::default()
            },
        )?;
    }
    Ok(created)
}

pub fn list(conn: &Connection, project: &str) -> Result<Vec<ProjectContext>, StoreError> {
    let project = get_project(conn, project)?;
    let mut stmt = conn.prepare(
        "SELECT id, name, instructions, revision, archived, paths, limit_paths, owns,
                team_user_id,
                (SELECT CASE WHEN v.approved IS NULL THEN v.version END
                 FROM project_context_version v WHERE v.context_id = project_context.id
                 ORDER BY v.version DESC LIMIT 1)
         FROM project_context WHERE project_id = ?1 ORDER BY archived, name, id",
    )?;
    let mut links = conn.prepare(
        "SELECT l.agent_id, u.id, u.name, l.model, l.effort,
                a.enabled AND NOT u.disabled AND EXISTS (
                    SELECT 1 FROM agent_project ap JOIN project_context c ON c.project_id = ap.project_id
                    WHERE ap.agent_id = a.id AND c.id = l.context_id)
         FROM project_context_agent l JOIN agent a ON a.id = l.agent_id
         JOIN user u ON u.id = a.user_id WHERE l.active = 1 AND l.context_id = ?1
         ORDER BY u.name, a.id",
    )?;
    let rows = stmt.query_map([project.id], |row| {
        Ok(ProjectContext {
            id: row.get(0)?,
            name: row.get(1)?,
            instructions: row.get(2)?,
            revision: row.get(3)?,
            archived: row.get(4)?,
            paths: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_default(),
            limit_paths: row.get(6)?,
            owns: row.get(7)?,
            team_user_id: row.get(8)?,
            pending_version: row.get(9)?,
            agents: Vec::new(),
        })
    })?;
    rows.map(|row| {
        let mut context = row?;
        context.agents = links
            .query_map([context.id], |row| {
                Ok(ContextAgent {
                    agent_id: row.get(0)?,
                    user_id: row.get(1)?,
                    name: row.get(2)?,
                    model: row.get(3)?,
                    effort: row.get(4)?,
                    available: row.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(context)
    })
    .collect()
}

/// One context of the project.
pub(crate) fn find(
    conn: &Connection,
    project: &str,
    id: i64,
) -> Result<ProjectContext, StoreError> {
    list(conn, project)?
        .into_iter()
        .find(|context| context.id == id)
        .ok_or_else(|| not_found("project context"))
}

/// Gives an area to a team, or takes it from the one that has it. An area has
/// one owning team, so one that another team holds is refused. The revision is
/// left alone: agents keep their sessions.
pub(crate) fn set_owner(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    context: i64,
    team: Option<i64>,
) -> Result<(), StoreError> {
    let (project, name, archived, current) = tx
        .query_row(
            "SELECT project_id, name, archived, team_user_id FROM project_context WHERE id = ?1",
            [context],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| not_found("project context"))?;
    if let Some(team) = team {
        if archived {
            return Err(invalid(format!("the context {name:?} is archived")));
        }
        if current.is_some_and(|owner| owner != team) {
            return Err(conflict(format!(
                "the context {name:?} already has an owning team"
            )));
        }
        // An agent team holds areas only where the agent may work.
        let outside: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM agent a WHERE a.user_id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM agent_project ap WHERE ap.agent_id = a.id AND ap.project_id = ?2))",
            params![team, project],
            |row| row.get(0),
        )?;
        if outside {
            return Err(invalid(
                "an agent team can only own areas of projects its agent is registered for",
            ));
        }
    }
    tx.execute(
        "UPDATE project_context SET team_user_id = ?1 WHERE id = ?2",
        params![team, context],
    )?;
    emit(
        tx,
        now,
        actor,
        project,
        "project_context",
        context,
        "project_context.owner_changed",
        &json!({"from": current, "to": team}),
    )
}

pub fn linked_to_agent(
    conn: &Connection,
    agent: i64,
) -> Result<Vec<(String, i64, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT p.key, c.id, c.name FROM project_context_agent l
         JOIN project_context c ON c.id = l.context_id JOIN project p ON p.id = c.project_id
         WHERE l.agent_id = ?1 AND l.active = 1 AND c.archived = 0 ORDER BY p.key, c.name",
    )?;
    Ok(stmt
        .query_map([agent], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn check_tag(conn: &Connection, project: i64, context: i64) -> Result<(), StoreError> {
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_context WHERE id = ?1 AND project_id = ?2 AND archived = 0)",
        params![context, project], |row| row.get::<_, bool>(0),
    )? {
        Ok(())
    } else {
        Err(invalid("choose an active context from this project"))
    }
}

/// The most characters of the line saying what a context owns.
pub const MAX_OWNS_CHARS: usize = 200;

fn clean_owns(text: &str) -> Result<String, StoreError> {
    let text = text.trim();
    if text.chars().count() > MAX_OWNS_CHARS || text.chars().any(char::is_control) {
        return Err(invalid(format!(
            "what a context owns must be one line of at most {MAX_OWNS_CHARS} characters"
        )));
    }
    Ok(text.to_string())
}

pub fn save(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    id: Option<i64>,
    input: ContextInput,
) -> Result<ProjectContext, StoreError> {
    if !can_manage(actor) {
        return save_own(tx, now, actor, project, id, input);
    }
    let key = project;
    let project = get_project(tx, key)?;
    let name = contexts::clean_name(&input.name)?;
    let instructions = input
        .instructions
        .as_deref()
        .map(contexts::clean_instructions)
        .transpose()?;
    let duplicate = |err| {
        refusal(err, || {
            format!("this project already has a context named {name:?}")
        })
    };
    let owns = input.owns.as_deref().map(clean_owns).transpose()?;
    let wanted = input
        .paths
        .as_deref()
        .map(areas::normalize_all)
        .transpose()?;
    let encode = |paths: &[String]| serde_json::to_string(paths).unwrap_or_else(|_| "[]".into());
    let (id, changed, kind, paths) = if let Some(id) = id {
        let current = tx.query_row(
            "SELECT name, instructions, archived, paths FROM project_context WHERE id = ?1 AND project_id = ?2",
            params![id, project.id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, bool>(2)?, row.get::<_, String>(3)?)),
        ).optional()?.ok_or_else(|| not_found("project context"))?;
        let stored: Vec<String> = serde_json::from_str(&current.3).unwrap_or_default();
        let paths = wanted.unwrap_or_else(|| stored.clone());
        let instructions = instructions.unwrap_or_else(|| current.1.clone());
        let rewritten = current.1 != instructions;
        if rewritten {
            area_versions::record_in_force(tx, now, actor.user_id, id, &instructions)?;
        }
        let changed = current.0 != name || rewritten || current.2 != input.archived;
        if changed {
            tx.execute(
                "UPDATE project_context SET name = ?1, instructions = ?2, archived = ?3,
                 revision = revision + 1 WHERE id = ?4",
                params![name, instructions, input.archived, id],
            )
            .map_err(duplicate)?;
        }
        // Paths alone leave the revision, so the agents keep their sessions.
        let moved = paths != stored;
        if moved {
            areas::check_context_paths(&paths)?;
            tx.execute(
                "UPDATE project_context SET paths = ?1 WHERE id = ?2",
                params![encode(&paths), id],
            )?;
        }
        // Like the paths, the switch leaves the revision alone.
        let switched = match input.limit_paths {
            Some(on) => {
                tx.execute(
                    "UPDATE project_context SET limit_paths = ?1
                     WHERE id = ?2 AND limit_paths <> ?1",
                    params![on, id],
                )? > 0
            }
            None => false,
        };
        // Nor does the line about what it owns: it is told again by itself.
        let reworded = match &owns {
            Some(owns) => {
                tx.execute(
                    "UPDATE project_context SET owns = ?1 WHERE id = ?2 AND owns <> ?1",
                    params![owns, id],
                )? > 0
            }
            None => false,
        };
        (
            id,
            changed || moved || switched || reworded,
            "project_context.updated",
            paths,
        )
    } else {
        let paths = wanted.unwrap_or_default();
        areas::check_context_paths(&paths)?;
        let instructions = instructions.unwrap_or_default();
        tx.execute(
            "INSERT INTO project_context
                 (project_id, name, instructions, archived, paths, limit_paths, owns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                project.id,
                name,
                instructions,
                input.archived,
                encode(&paths),
                input.limit_paths.unwrap_or(true),
                owns.unwrap_or_default()
            ],
        )
        .map_err(duplicate)?;
        let created = tx.last_insert_rowid();
        if !instructions.is_empty() {
            area_versions::record_in_force(tx, now, actor.user_id, created, &instructions)?;
        }
        (created, true, "project_context.created", paths)
    };
    if changed {
        emit(
            tx,
            now,
            actor,
            project.id,
            "project_context",
            id,
            kind,
            &json!({"name": name, "archived": input.archived, "paths": paths}),
        )?;
    }
    find(tx, key, id)
}

/// What the agent team that owns an area may change there, when it may manage
/// its contexts: the instructions, which wait for approval, and the paths. The
/// rest of `input` must say what is stored or nothing.
fn save_own(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    id: Option<i64>,
    input: ContextInput,
) -> Result<ProjectContext, StoreError> {
    let forbidden = |why: &str| StoreError::from(Rejection::Forbidden(why.into()));
    let Some(id) = id else {
        return Err(forbidden("creating a context requires the owner"));
    };
    let key = project;
    let project = get_project(tx, key)?;
    let current = find(tx, key, id)?;
    let may: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent WHERE user_id = ?1 AND manage_contexts = 1)",
        [actor.user_id],
        |row| row.get(0),
    )?;
    if !may || current.team_user_id != Some(actor.user_id) {
        return Err(forbidden(
            "changing a context requires the owner, or the agent team that owns the area \
             and may manage its contexts",
        ));
    }
    if current.archived {
        return Err(conflict("an archived context cannot be changed"));
    }
    if contexts::clean_name(&input.name)? != current.name
        || input.archived
        || input
            .owns
            .as_deref()
            .is_some_and(|owns| owns.trim() != current.owns)
        || input
            .limit_paths
            .is_some_and(|limit| limit != current.limit_paths)
    {
        return Err(forbidden(
            "a team changes the instructions and paths of its area; the rest is the owner's",
        ));
    }
    if let Some(text) = input.instructions.as_deref() {
        let text = contexts::clean_instructions(text)?;
        area_versions::propose(tx, now, actor, project.id, id, &text)?;
    }
    if let Some(paths) = input.paths.as_deref() {
        let paths = areas::normalize_all(paths)?;
        if paths != current.paths {
            areas::check_context_paths(&paths)?;
            tx.execute(
                "UPDATE project_context SET paths = ?1 WHERE id = ?2",
                params![
                    serde_json::to_string(&paths).unwrap_or_else(|_| "[]".into()),
                    id
                ],
            )?;
            emit(
                tx,
                now,
                actor,
                project.id,
                "project_context",
                id,
                "project_context.updated",
                &json!({"name": current.name, "archived": false, "paths": paths}),
            )?;
        }
    }
    find(tx, key, id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

pub fn provider(command: &str) -> Option<Provider> {
    let stem = std::path::Path::new(command).file_stem()?.to_str()?;
    if stem.eq_ignore_ascii_case("claude") {
        Some(Provider::Claude)
    } else if stem.eq_ignore_ascii_case("codex") {
        Some(Provider::Codex)
    } else {
        None
    }
}

pub fn set_link(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    context_id: i64,
    agent_id: i64,
    input: LinkInput,
) -> Result<(), StoreError> {
    require_manager(actor)?;
    let project = get_project(tx, project)?;
    let archived = tx
        .query_row(
            "SELECT archived FROM project_context WHERE id = ?1 AND project_id = ?2",
            params![context_id, project.id],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .ok_or_else(|| not_found("project context"))?;
    let changed = if input.unlink {
        tx.execute(
            "UPDATE project_context_agent SET active = 0, generation = generation + 1
             WHERE context_id = ?1 AND agent_id = ?2 AND active = 1",
            params![context_id, agent_id],
        )?
    } else {
        let agent = agents::agent_config(tx, agent_id)?;
        if archived || !agent.projects.contains(&project.key) {
            return Err(invalid(
                "link an active context to an agent registered for this project",
            ));
        }
        let model = agents::clean_model(input.model.as_deref())?;
        let effort = input
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let provider = agent
            .private
            .as_ref()
            .and_then(|settings| provider(&settings.command));
        if (model.is_some() || effort.is_some()) && provider.is_none() {
            return Err(invalid(
                "model and effort overrides require a Claude or Codex agent",
            ));
        }
        if let Some(effort) = effort {
            let valid = match provider {
                Some(Provider::Claude) => matches!(effort, "low" | "medium" | "high" | "max"),
                Some(Provider::Codex) => {
                    matches!(effort, "minimal" | "low" | "medium" | "high" | "xhigh")
                }
                None => false,
            };
            if !valid {
                return Err(invalid("this effort is unavailable for the selected agent"));
            }
        }
        tx.execute(
            "INSERT INTO project_context_agent (context_id, agent_id, model, effort) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (context_id, agent_id) DO UPDATE SET model = excluded.model,
             effort = excluded.effort, active = 1, generation = generation + 1
             WHERE active = 0 OR model IS NOT excluded.model OR effort IS NOT excluded.effort",
            params![context_id, agent_id, model, effort],
        )?
    };
    if changed > 0 {
        emit(
            tx,
            now,
            actor,
            project.id,
            "project_context",
            context_id,
            if input.unlink {
                "project_context.agent_unlinked"
            } else {
                "project_context.agent_linked"
            },
            &json!({"agent_id": agent_id}),
        )?;
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Selected {
    pub id: Option<i64>,
    pub name: Option<String>,
    pub revision: Option<i64>,
    pub session_id: Option<i64>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub reason: &'static str,
}

pub(crate) fn launch_profile(agent: &Agent) -> String {
    let settings = agent.private.as_ref().map(|private| {
        (
            &private.command,
            &private.args,
            &private.model,
            &private.work_dir,
        )
    });
    format!(
        "{:x}",
        Sha256::digest(json!(settings).to_string().as_bytes())
    )
}

pub fn launch_matches(conn: &Connection, session: i64, agent: &Agent) -> Result<bool, StoreError> {
    let expected: String = conn.query_row(
        "SELECT profile FROM project_context_session WHERE session_id = ?1 AND agent_id = ?2
         UNION ALL
         SELECT profile FROM card_thread WHERE session_id = ?1 AND agent_id = ?2",
        params![session, agent.id],
        |row| row.get(0),
    )?;
    Ok(expected == launch_profile(agent))
}

pub(crate) fn resolve(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    agent: &Agent,
    issue: i64,
    project: i64,
) -> Result<Option<Selected>, StoreError> {
    let tag = tx.query_row(
        "SELECT context_id FROM issue WHERE id = ?1",
        [issue],
        |row| row.get::<_, Option<i64>>(0),
    )?;
    let own = team_area(tx, agent.user_id, project, tag)?;
    let Some(id) = own.or(tag) else {
        // A project switches to issue-driven selection when its first context is
        // configured. One that only names paths is not: it may be what a named
        // area was.
        let configured = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_context c WHERE c.project_id = ?1
             AND (c.paths = '[]' OR c.instructions <> '' OR EXISTS(
                 SELECT 1 FROM project_context_agent l WHERE l.context_id = c.id)))",
            [project],
            |row| row.get::<_, bool>(0),
        )?;
        return Ok(configured.then_some(Selected {
            reason: "no task context selected",
            ..Selected::default()
        }));
    };
    let context = tx.query_row(
        "SELECT name, instructions, revision, archived FROM project_context WHERE id = ?1 AND project_id = ?2",
        params![id, project],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?, row.get::<_, bool>(3)?)),
    )?;
    let (name, instructions, revision, archived) = context;
    if archived {
        return Ok(Some(Selected {
            reason: "task context is archived",
            ..Selected::default()
        }));
    }
    let link = tx
        .query_row(
            "SELECT model, effort, generation, active FROM project_context_agent
         WHERE context_id = ?1 AND agent_id = ?2",
            params![id, agent.id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?;
    // A team needs no link to its own area; a link there only holds the
    // team's model and effort.
    let (model, effort, generation) = match link {
        Some((model, effort, generation, true)) => (model, effort, generation),
        Some((_, _, generation, false)) if own.is_some() => (None, None, generation),
        None if own.is_some() => (None, None, 0),
        _ => {
            return Ok(Some(Selected {
                reason: "agent is not linked to the task context",
                ..Selected::default()
            }));
        }
    };
    let profile = launch_profile(agent);
    let existing: Option<i64> = tx
        .query_row(
            "SELECT session_id FROM project_context_session WHERE context_id = ?1 AND agent_id = ?2
         AND revision = ?3 AND generation = ?4 AND profile = ?5",
            params![id, agent.id, revision, generation, profile],
            |row| row.get(0),
        )
        .optional()?;
    let session_id = if let Some(existing) = existing {
        existing
    } else {
        let author = actor.unwrap_or(agent.user_id);
        tx.execute(
            "INSERT INTO agent_context (agent_id, name, created_by, created, updated, instructions,
             instructions_by, instructions_approved_version, instructions_approved_by, project_owned)
             VALUES (?1, char(1) || (SELECT COALESCE(MAX(id), 0) + 1 FROM agent_context),
                     ?2, ?3, ?3, ?4, ?2, 1, ?2, 1)",
            params![agent.id, author, now, instructions],
        )?;
        let session = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO project_context_session (session_id, context_id, agent_id, revision, generation, profile)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![session, id, agent.id, revision, generation, profile],
        )?;
        session
    };
    Ok(Some(Selected {
        id: Some(id),
        name: Some(name),
        revision: Some(revision),
        session_id: Some(session_id),
        model,
        effort,
        reason: if own.is_some() && own != tag {
            "the team's own area applied"
        } else {
            "task context applied"
        },
    }))
}

/// The area of its own a team works from on a card tagged `tag`: the tag when
/// the team owns it, else the only one it owns in the project. `None` leaves
/// the run to the card's tag.
fn team_area(
    conn: &Connection,
    user: i64,
    project: i64,
    tag: Option<i64>,
) -> Result<Option<i64>, StoreError> {
    let owned = conn
        .prepare(
            "SELECT id FROM project_context
             WHERE team_user_id = ?1 AND project_id = ?2 AND archived = 0",
        )?
        .query_map([user, project], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(match (tag, owned.as_slice()) {
        (Some(tag), owned) if owned.contains(&tag) => Some(tag),
        (_, [only]) => Some(*only),
        _ => None,
    })
}

/// The issue's id and the area its first message describes: the one the run
/// was started with, or for a preview the one a run of the agent would take
/// (as [`team_area`] chooses). One statement, as a message is built from a
/// fixed number of them.
pub(crate) fn issue_and_area(
    conn: &Connection,
    project: i64,
    number: i64,
    run: Option<i64>,
    agent: i64,
) -> Result<(i64, Option<i64>), StoreError> {
    Ok(conn.query_row(
        "SELECT i.id, COALESCE(
             (SELECT r.project_context_id FROM run r WHERE r.id = ?3),
             CASE WHEN ?3 IS NULL THEN COALESCE(
                 (SELECT c.id FROM agent a JOIN project_context c ON c.team_user_id = a.user_id
                  WHERE a.id = ?4 AND c.id = i.context_id AND c.archived = 0),
                 (SELECT MIN(c.id) FROM agent a
                  JOIN project_context c ON c.team_user_id = a.user_id
                  WHERE a.id = ?4 AND c.project_id = i.project_id AND c.archived = 0
                  HAVING COUNT(*) = 1))
             END,
             i.context_id)
         FROM issue i WHERE i.project_id = ?1 AND i.number = ?2",
        params![project, number, run, agent],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Why the session `session` had to start anew although an earlier one was
/// saved: the team's engine changed, or its thread on the card cannot be
/// continued.
pub(crate) fn engine_replaced(
    conn: &Connection,
    session: i64,
) -> Result<Option<String>, StoreError> {
    if let Some(why) = crate::threads::replaced(conn, session)? {
        return Ok(Some(why));
    }
    let changed: bool = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM project_context_session new
             JOIN project_context_session old ON old.session_id = (
                 SELECT MAX(s.session_id) FROM project_context_session s
                 JOIN agent_context a ON a.id = s.session_id
                 WHERE s.context_id = new.context_id AND s.agent_id = new.agent_id
                   AND s.session_id <> new.session_id AND a.session_ref IS NOT NULL)
             WHERE new.session_id = ?1
               AND (old.profile <> new.profile OR old.generation <> new.generation))",
        [session],
        |row| row.get(0),
    )?;
    Ok(changed.then(|| "the team's engine changed".to_string()))
}
