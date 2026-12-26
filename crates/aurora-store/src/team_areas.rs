//! A team's work project by project: the area it holds in each, and what the
//! owner does with it (see `crate::teams`). Adding a project to an agent team
//! also allows its agent there; removing it takes that back.

use rusqlite::{Connection, Transaction, params};

use crate::StoreError;
use crate::agents::{self, AgentPatch};
use crate::area_versions;
use crate::auth::Principal;
use crate::events;
use crate::project_contexts::{self, ContextInput, ProjectContext};
use crate::projects::{Rejection, conflict, get_project, list_projects, not_found};
use crate::teams::{self, Team, TeamPatch, TeamSort};

/// One project of a team.
#[derive(Debug, Clone)]
pub struct TeamProject {
    pub key: String,
    pub name: String,
    /// `None` when an agent team may work there and holds no area yet.
    pub area: Option<ProjectContext>,
    /// The team's cards there that are not finished or canceled.
    pub open_cards: i64,
}

/// The areas the team holds, and the projects `allowed` (an agent team's
/// allow-list) it holds none in. Archived areas are left out.
pub fn projects_of(
    conn: &Connection,
    team: &Team,
    allowed: &[String],
) -> Result<Vec<TeamProject>, StoreError> {
    let mut rows = Vec::new();
    for project in list_projects(conn)? {
        let held = team.areas.iter().any(|area| area.project == project.key);
        if !held && !allowed.contains(&project.key) {
            continue;
        }
        let areas: Vec<_> = if held {
            project_contexts::list(conn, &project.key)?
                .into_iter()
                .filter(|area| area.team_user_id == Some(team.user_id) && !area.archived)
                .collect()
        } else {
            Vec::new()
        };
        if areas.is_empty() && !allowed.contains(&project.key) {
            continue;
        }
        let open_cards = conn.query_row(
            "SELECT COUNT(*) FROM issue i JOIN \"column\" c ON c.id = i.column_id
             WHERE i.assignee_id = ?1 AND i.project_id = ?2 AND i.archived = 0
               AND c.state_type NOT IN ('completed', 'canceled')",
            params![team.user_id, project.id],
            |row| row.get(0),
        )?;
        let row = |area| TeamProject {
            key: project.key.clone(),
            name: project.name.clone(),
            area,
            open_cards,
        };
        if areas.is_empty() {
            rows.push(row(None));
        } else {
            rows.extend(areas.into_iter().map(|area| row(Some(area))));
        }
    }
    Ok(rows)
}

fn require_owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only the owner can manage teams".into()).into())
    }
}

/// Allows an agent team's agent in the project, or takes that back.
fn allow(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team: &Team,
    key: &str,
    on: bool,
) -> Result<(), StoreError> {
    let Some(agent) = team.agent_id else {
        return Ok(());
    };
    let mut projects = agents::agent_config(tx, agent)?.projects;
    if projects.iter().any(|p| p == key) == on {
        return Ok(());
    }
    if on {
        projects.push(key.to_string());
    } else {
        projects.retain(|p| p != key);
    }
    let patch = AgentPatch {
        projects: Some(projects),
        ..AgentPatch::default()
    };
    agents::update_agent(tx, now, actor, agent, patch).map(drop)
}

fn set_areas(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team: &Team,
    areas: Vec<i64>,
) -> Result<(), StoreError> {
    let patch = TeamPatch {
        areas: Some(areas),
        ..TeamPatch::default()
    };
    teams::update(tx, now, actor, team.user_id, patch).map(drop)
}

fn held(team: &Team) -> Vec<i64> {
    team.areas.iter().map(|area| area.context_id).collect()
}

/// The area `id` of the project when this team holds it.
fn own_area(
    tx: &Transaction<'_>,
    team: i64,
    key: &str,
    id: i64,
) -> Result<ProjectContext, StoreError> {
    let area = project_contexts::find(tx, key, id)?;
    if area.team_user_id != Some(team) {
        return Err(not_found("area of this team"));
    }
    Ok(area)
}

fn archived_input(area: &ProjectContext, archived: bool) -> ContextInput {
    ContextInput {
        name: area.name.clone(),
        archived,
        ..ContextInput::default()
    }
}

/// Adds the project to the team and returns its area there. An area left
/// without a team under the team's name comes back; else a new one is made.
pub fn add_project(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team: i64,
    key: &str,
) -> Result<i64, StoreError> {
    require_owner(actor)?;
    let team = teams::get(tx, team)?;
    get_project(tx, key)?;
    allow(tx, now, actor, &team, key, true)?;
    let areas = project_contexts::list(tx, key)?;
    if let Some(area) = areas
        .iter()
        .find(|area| area.team_user_id == Some(team.user_id) && !area.archived)
    {
        return Ok(area.id);
    }
    let taken = |name: &str| areas.iter().find(|a| a.name.eq_ignore_ascii_case(name));
    let mut name = team.name.clone();
    let mut number = 1;
    let left = loop {
        match taken(&name) {
            None => break None,
            Some(area) if area.team_user_id.is_none_or(|t| t == team.user_id) => break Some(area),
            Some(_) => {
                number += 1;
                name = format!("{}-{number}", team.name);
            }
        }
    };
    let id = match left {
        Some(area) => {
            if area.archived {
                let input = archived_input(area, false);
                project_contexts::save(tx, now, actor, key, Some(area.id), input)?;
            }
            area.id
        }
        None => {
            let input = ContextInput {
                name,
                // Aurora cannot limit what a person's own agent changes.
                limit_paths: Some(team.sort == TeamSort::Agent),
                ..ContextInput::default()
            };
            project_contexts::save(tx, now, actor, key, None, input)?.id
        }
    };
    let mut areas = held(&team);
    areas.push(id);
    set_areas(tx, now, actor, &team, areas)?;
    Ok(id)
}

/// Takes the area (if any) from the team, leaving it without one; an empty one
/// is archived. An agent team that holds no other area there loses access.
pub fn remove_project(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team: i64,
    key: &str,
    area: Option<i64>,
) -> Result<(), StoreError> {
    require_owner(actor)?;
    let team = teams::get(tx, team)?;
    let project = get_project(tx, key)?;
    if let Some(id) = area {
        let area = own_area(tx, team.user_id, key, id)?;
        let left = held(&team).into_iter().filter(|held| *held != id).collect();
        set_areas(tx, now, actor, &team, left)?;
        if area.instructions.trim().is_empty()
            && area.paths.is_empty()
            && area.pending_version.is_none()
        {
            project_contexts::save(tx, now, actor, key, Some(id), archived_input(&area, true))?;
        }
    }
    let other: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM project_context
         WHERE team_user_id = ?1 AND project_id = ?2 AND archived = 0)",
        params![team.user_id, project.id],
        |row| row.get(0),
    )?;
    if !other {
        allow(tx, now, actor, &team, key, false)?;
    }
    Ok(())
}

/// What the team's window sets for one project.
#[derive(Debug, Clone, Default)]
pub struct AreaText {
    pub instructions: String,
    pub paths: Vec<String>,
    /// Absent keeps the stored switch.
    pub limit_paths: Option<bool>,
}

/// Saves the owner's text of the team's area, making the area first when the
/// team has none there. Returns the area.
pub fn save_area(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team: i64,
    key: &str,
    area: Option<i64>,
    text: AreaText,
) -> Result<i64, StoreError> {
    require_owner(actor)?;
    let id = match area {
        Some(id) => id,
        None => add_project(tx, now, actor, team, key)?,
    };
    let area = own_area(tx, team, key, id)?;
    if area.archived {
        return Err(conflict("an archived area cannot be changed"));
    }
    let input = ContextInput {
        instructions: Some(text.instructions),
        paths: Some(text.paths),
        limit_paths: text.limit_paths,
        ..archived_input(&area, false)
    };
    project_contexts::save(tx, now, actor, key, Some(id), input)?;
    Ok(id)
}

/// Puts the waiting instructions of the team's area in force.
pub fn approve(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team: i64,
    key: &str,
    area: i64,
    version: i64,
) -> Result<(), StoreError> {
    require_owner(actor)?;
    own_area(tx, team, key, area)?;
    area_versions::approve(tx, now, actor, key, area, version).map(drop)
}

/// An area of the project that no team holds and that is not archived.
fn unowned(tx: &Transaction<'_>, key: &str, id: i64) -> Result<ProjectContext, StoreError> {
    let area = project_contexts::find(tx, key, id)?;
    if area.team_user_id.is_some() || area.archived {
        return Err(conflict("the area was given away or archived already"));
    }
    Ok(area)
}

/// Gives an area without a team to one.
pub fn give(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    area: i64,
    team: i64,
) -> Result<(), StoreError> {
    require_owner(actor)?;
    unowned(tx, key, area)?;
    teams::find(tx, &teams::Named::Id(team))?;
    let team = teams::get(tx, team)?;
    allow(tx, now, actor, &team, key, true)?;
    let mut areas = held(&team);
    areas.push(area);
    set_areas(tx, now, actor, &team, areas)
}

/// Archives an area without a team.
pub fn archive(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    area: i64,
) -> Result<(), StoreError> {
    require_owner(actor)?;
    let area = unowned(tx, key, area)?;
    let input = archived_input(&area, true);
    project_contexts::save(tx, now, actor, key, Some(area.id), input).map(drop)
}

/// One change of a team, in words.
#[derive(Debug, Clone)]
pub struct HistoryLine {
    pub what: String,
    pub by: Option<String>,
    pub at: i64,
}

fn words(kind: &str, payload: &serde_json::Value) -> String {
    match kind {
        "team.created" => "Made the team".into(),
        "team.deleted" => "Deleted the team".into(),
        _ => {
            let changed: Vec<&str> = payload["changes"]
                .as_object()
                .into_iter()
                .flat_map(|changes| changes.keys())
                .map(|field| match field.as_str() {
                    "name" => "name",
                    "description" => "description",
                    "duty" => "sort",
                    "enabled" => "takes work",
                    "members" => "members",
                    "areas" => "projects",
                    _ => "settings",
                })
                .collect();
            format!("Changed {}", changed.join(", "))
        }
    }
}

/// The team's changes, the newest first.
pub fn history(conn: &Connection, team: i64) -> Result<Vec<HistoryLine>, StoreError> {
    let mut lines = Vec::new();
    for event in events::entity_events(conn, "team", team, 50)? {
        let by = match event.actor {
            Some(id) => Some(crate::auth::get_user(conn, id)?.name),
            None => None,
        };
        lines.push(HistoryLine {
            what: words(&event.kind, &event.payload),
            by,
            at: event.created,
        });
    }
    lines.reverse();
    Ok(lines)
}
