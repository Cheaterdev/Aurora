//! Teams: what a person addresses. An **agent team** is a registry entry
//! ([`crate::agents`]) with its user; a **human team** is a set of people with
//! a user of its own that nobody signs in as. Both are identified by that user.
//! A human team has no engine or rights: each member acts with their own.
//!
//! An area is a project context; its owning team is stored on it, so it has at
//! most one. Only the owner writes teams.
//!
//! A new team's name can be written as `@name` and is unique among users.
//! Agents registered before keep the name they have.
//!
//! # Cards
//!
//! A card is given to a team. Every person has a team of their own, made with
//! the account ([`create_personal`]); naming the person as assignee means that
//! team ([`assignee_for`]). Giving a card to an agent team which owns an area
//! of the project sets the card's area ([`area_for`]).
//!
//! # Events
//!
//! Entity kind `team`, the team's user id as entity id, no project:
//!
//! * `team.created` `{name, sort, duty, members: [user id], areas: [context id]}`
//! * `team.updated` `{changes: {field: {from, to}}}` for `name`, `duty`,
//!   `enabled`, `members` and `areas`; `{"changed": true}` for `description`
//! * `team.deleted` `{name}`, for a team of people
//!
//! Each area that changes hands also logs `project_context.owner_changed` in
//! its project. An agent team's registry entry logs `agent.*` as usual.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::agents::{self, AgentPatch, NewAgent};
use crate::auth::{self, Principal, Role};
use crate::comments;
use crate::project_contexts;
use crate::projects::{Rejection, emit_as, invalid, not_found, refusal};

pub const MAX_DESCRIPTION_CHARS: usize = agents::MAX_DESCRIPTION_CHARS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TeamSort {
    Agent,
    Human,
}

/// Whether a team holds areas of its own or acts on anyone's work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Duty {
    #[default]
    Owner,
    Role,
}

impl Duty {
    fn as_str(self) -> &'static str {
        match self {
            Duty::Owner => "owner",
            Duty::Role => "role",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    pub user_id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Area {
    pub context_id: i64,
    /// Project key.
    pub project: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Team {
    pub user_id: i64,
    pub name: String,
    pub sort: TeamSort,
    /// What the team owns or does, in words.
    pub description: String,
    pub duty: Duty,
    /// Off: nothing new is given to it.
    pub enabled: bool,
    /// The own team of one person.
    pub personal: bool,
    /// The registry entry of an agent team.
    pub agent_id: Option<i64>,
    /// Empty for an agent team.
    pub members: Vec<Member>,
    pub areas: Vec<Area>,
}

#[derive(Debug, Clone, Default)]
pub struct NewHumanTeam {
    pub name: String,
    pub description: String,
    pub duty: Duty,
    /// User ids of people.
    pub members: Vec<i64>,
    /// Context ids.
    pub areas: Vec<i64>,
}

/// Only the fields that are present change; `members` and `areas` replace the
/// whole list. `name` and `members` are for human teams.
#[derive(Debug, Clone, Default)]
pub struct TeamPatch {
    pub name: Option<String>,
    pub description: Option<String>,
    pub duty: Option<Duty>,
    pub enabled: Option<bool>,
    pub members: Option<Vec<i64>>,
    pub areas: Option<Vec<i64>>,
}

fn require_owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only the owner can manage teams".into()).into())
    }
}

fn clean_description(text: &str) -> Result<String, StoreError> {
    let text = text.trim();
    if text.chars().count() > MAX_DESCRIPTION_CHARS || text.contains('\0') {
        return Err(invalid(format!(
            "description must be at most {MAX_DESCRIPTION_CHARS} characters"
        )));
    }
    Ok(text.to_string())
}

/// A team or a user as a caller names it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Named {
    Id(i64),
    Name(String),
}

/// Which team holds a card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Brief {
    pub user_id: i64,
    pub name: String,
    pub sort: TeamSort,
}

// ---- reading ----

/// The enabled user called `name` (any ASCII case): a team or anyone else.
pub fn user_named(conn: &Connection, name: &str) -> Result<i64, StoreError> {
    conn.query_row(
        "SELECT id FROM user WHERE name = ?1 COLLATE NOCASE AND disabled = 0",
        [name.trim()],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| invalid(format!("no user or team named {name:?}")))
}

/// The user id of the team `wanted`. A person's name is not their team's.
pub fn find(conn: &Connection, wanted: &Named) -> Result<i64, StoreError> {
    let (id, name) = match wanted {
        Named::Id(id) => (Some(*id), None),
        Named::Name(name) => (None, Some(name.trim())),
    };
    let found: Option<i64> = conn
        .query_row(
            "SELECT u.id FROM user u
             WHERE (u.id = ?1 OR u.name = ?2 COLLATE NOCASE)
               AND (u.id IN (SELECT user_id FROM agent)
                    OR u.id IN (SELECT user_id FROM human_team WHERE removed IS NULL))",
            params![id, name],
            |row| row.get(0),
        )
        .optional()?;
    found.ok_or_else(|| not_found("team"))
}

/// `None` for a user that is not a team.
pub fn brief(conn: &Connection, user_id: i64) -> Result<Option<Brief>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT u.name, h.user_id IS NOT NULL FROM user u
             LEFT JOIN agent a ON a.user_id = u.id
             LEFT JOIN human_team h ON h.user_id = u.id
             WHERE u.id = ?1 AND (a.id IS NOT NULL OR h.user_id IS NOT NULL)",
            [user_id],
            |row| {
                Ok(Brief {
                    user_id,
                    name: row.get(0)?,
                    sort: if row.get::<_, bool>(1)? {
                        TeamSort::Human
                    } else {
                        TeamSort::Agent
                    },
                })
            },
        )
        .optional()?)
}

/// Whether the user stands for a human team.
pub fn is_human_team(conn: &Connection, user_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM human_team WHERE user_id = ?1)",
        [user_id],
        |row| row.get(0),
    )?)
}

/// The name of the human team holding the issue, when one does.
pub(crate) fn holding(conn: &Connection, issue_id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT u.name FROM issue i JOIN human_team h ON h.user_id = i.assignee_id
             JOIN user u ON u.id = h.user_id WHERE i.id = ?1",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// What is said wherever a card of the human team `name` could have started a
/// run.
pub fn no_run_note(name: &str) -> String {
    format!(
        "no run was started: the card belongs to the human team {name}, whose members do it with \
         their own agents (MCP tool get_brief)"
    )
}

/// Why the agent may not be started on the issue to do it: a human team holds
/// the card. A role team acts on anyone's work, so it may; so may a run that
/// answers a mention or a review request, which callers leave out.
pub(crate) fn kept_for_people(
    conn: &Connection,
    issue_id: i64,
    agent_id: i64,
) -> Result<Option<String>, StoreError> {
    let role_team: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent WHERE id = ?1 AND duty = 'role')",
        [agent_id],
        |row| row.get(0),
    )?;
    if role_team {
        return Ok(None);
    }
    Ok(holding(conn, issue_id)?.map(|name| no_run_note(&name)))
}

pub fn get(conn: &Connection, user_id: i64) -> Result<Team, StoreError> {
    let found = conn
        .query_row(
            "SELECT u.name, a.id, COALESCE(a.description, h.description),
                    COALESCE(a.duty, h.duty), COALESCE(a.enabled, u.disabled = 0),
                    h.personal_of IS NOT NULL
             FROM user u
             LEFT JOIN agent a ON a.user_id = u.id
             LEFT JOIN human_team h ON h.user_id = u.id
             WHERE u.id = ?1 AND (a.id IS NOT NULL OR h.user_id IS NOT NULL)",
            [user_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()?;
    let (name, agent_id, description, duty, enabled, personal) =
        found.ok_or_else(|| not_found("team"))?;
    let members = conn
        .prepare(
            "SELECT u.id, u.name FROM human_team_member m JOIN user u ON u.id = m.user_id
             WHERE m.team_user_id = ?1 ORDER BY u.name, u.id",
        )?
        .query_map([user_id], |row| {
            Ok(Member {
                user_id: row.get(0)?,
                name: row.get(1)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let areas = conn
        .prepare(
            "SELECT c.id, p.key, c.name FROM project_context c JOIN project p ON p.id = c.project_id
             WHERE c.team_user_id = ?1 ORDER BY p.key, c.name, c.id",
        )?
        .query_map([user_id], |row| {
            Ok(Area {
                context_id: row.get(0)?,
                project: row.get(1)?,
                name: row.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(Team {
        user_id,
        name,
        sort: if agent_id.is_some() {
            TeamSort::Agent
        } else {
            TeamSort::Human
        },
        description,
        duty: if duty == "role" {
            Duty::Role
        } else {
            Duty::Owner
        },
        enabled,
        personal,
        agent_id,
        members,
        areas,
    })
}

/// Who a card given to `user` goes to: a person's own team, anyone else
/// themselves.
pub(crate) fn assignee_for(conn: &Connection, user: i64) -> Result<i64, StoreError> {
    let own: Option<i64> = conn
        .query_row(
            "SELECT user_id FROM human_team WHERE personal_of = ?1",
            [user],
            |row| row.get(0),
        )
        .optional()?;
    Ok(own.unwrap_or(user))
}

/// Whom `user` stands for in a stored condition: the person of a personal team,
/// or the agent an agent team was copied from.
pub(crate) fn stands_for(conn: &Connection, user: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT personal_of FROM human_team
             WHERE user_id = ?1 AND personal_of IS NOT NULL
             UNION ALL
             SELECT s.user_id FROM agent c JOIN agent s ON s.id = c.shares_limits_of
             WHERE c.user_id = ?1",
            [user],
            |row| row.get(0),
        )
        .optional()?)
}

/// The area a card of `project`, now in `current`, takes when it is given to
/// `user`: `None` leaves it. Only an agent team sets one: the area it owns
/// there, unless it owns several and no single one is meant.
pub(crate) fn area_for(
    conn: &Connection,
    user: i64,
    project: i64,
    current: Option<i64>,
) -> Result<Option<i64>, StoreError> {
    let owned = conn
        .prepare(
            "SELECT c.id FROM project_context c JOIN agent a ON a.user_id = c.team_user_id
             WHERE c.team_user_id = ?1 AND c.project_id = ?2 AND c.archived = 0",
        )?
        .query_map([user, project], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(match owned.as_slice() {
        [only] if current != Some(*only) => Some(*only),
        _ => None,
    })
}

/// A mentionable name from `wanted` and `suffix` which no user has yet.
pub(crate) fn free_name(
    conn: &Connection,
    wanted: &str,
    suffix: &str,
) -> Result<String, StoreError> {
    let base: String = wanted
        .trim()
        .chars()
        .map(|c| if comments::is_name_char(c) { c } else { '-' })
        .take(80)
        .collect();
    let mut name = format!("{base}{suffix}");
    let mut number = 1;
    while conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM user WHERE name = ?1 COLLATE NOCASE)",
        [&name],
        |row| row.get(0),
    )? {
        number += 1;
        name = format!("{base}{suffix}-{number}");
    }
    Ok(name)
}

/// Whether the schema has personal teams; upgrade tests make accounts on older
/// ones, and the upgrade gives those their teams.
pub(crate) fn has_personal_teams(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('human_team') WHERE name = 'personal_of')",
        [],
        |row| row.get(0),
    )?)
}

/// The person's own team, `<name>-team`, with them as its only member. Returns
/// the team's user.
pub(crate) fn create_personal(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    person: i64,
) -> Result<i64, StoreError> {
    let (name, disabled): (String, bool) = tx.query_row(
        "SELECT name, disabled FROM user WHERE id = ?1",
        [person],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let name = free_name(tx, &name, "-team")?;
    let team = auth::insert_user(tx, now, actor, &name, Role::Agent, None)?.id;
    if disabled {
        tx.execute("UPDATE user SET disabled = 1 WHERE id = ?1", [team])?;
    }
    tx.execute(
        "INSERT INTO human_team (user_id, created, updated, personal_of)
         VALUES (?1, ?2, ?2, ?3)",
        params![team, now, person],
    )?;
    tx.execute(
        "INSERT INTO human_team_member (team_user_id, user_id) VALUES (?1, ?2)",
        params![team, person],
    )?;
    emit_as(
        tx,
        now,
        actor,
        None,
        "team",
        team,
        "team.created",
        &json!({
            "name": name,
            "sort": TeamSort::Human,
            "duty": Duty::Owner,
            "members": [person],
            "areas": [],
        }),
    )?;
    Ok(team)
}

/// Refuses a card for a switched-off team of people. A person's own team is
/// only off when its person is, which is not this rule's to judge.
pub(crate) fn check_takes_cards(conn: &Connection, user_id: i64) -> Result<(), StoreError> {
    let off: Option<String> = conn
        .query_row(
            "SELECT u.name FROM human_team h JOIN user u ON u.id = h.user_id
             WHERE h.user_id = ?1 AND h.personal_of IS NULL AND u.disabled = 1",
            [user_id],
            |row| row.get(0),
        )
        .optional()?;
    match off {
        Some(name) => Err(invalid(format!(
            "the team {name} is switched off and takes no new cards"
        ))),
        None => Ok(()),
    }
}

/// All teams of both sorts, by name.
pub fn list(conn: &Connection) -> Result<Vec<Team>, StoreError> {
    let ids = conn
        .prepare(
            "SELECT id FROM user WHERE id IN (SELECT user_id FROM agent)
                OR id IN (SELECT user_id FROM human_team WHERE removed IS NULL)
             ORDER BY name COLLATE NOCASE, id",
        )?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    ids.into_iter().map(|id| get(conn, id)).collect()
}

// ---- writing ----

fn check_members(conn: &Connection, members: &[i64]) -> Result<BTreeSet<i64>, StoreError> {
    let members: BTreeSet<i64> = members.iter().copied().collect();
    for &id in &members {
        let user = auth::get_user(conn, id)?;
        if user.kind != "human" {
            return Err(invalid(format!(
                "only people can be members of a team; {} is not a person",
                user.name
            )));
        }
        if user.disabled {
            return Err(invalid(format!("{} is disabled", user.name)));
        }
    }
    Ok(members)
}

fn set_members(tx: &Transaction<'_>, team: i64, members: &BTreeSet<i64>) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM human_team_member WHERE team_user_id = ?1",
        [team],
    )?;
    for member in members {
        tx.execute(
            "INSERT INTO human_team_member (team_user_id, user_id) VALUES (?1, ?2)",
            params![team, member],
        )?;
    }
    Ok(())
}

/// Makes `wanted` exactly the areas of the team.
fn set_areas(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    team: i64,
    wanted: &[i64],
) -> Result<(), StoreError> {
    let wanted: BTreeSet<i64> = wanted.iter().copied().collect();
    let held: BTreeSet<i64> = tx
        .prepare("SELECT id FROM project_context WHERE team_user_id = ?1")?
        .query_map([team], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for &context in held.difference(&wanted) {
        project_contexts::set_owner(tx, now, actor, context, None)?;
    }
    for &context in wanted.difference(&held) {
        project_contexts::set_owner(tx, now, actor, context, Some(team))?;
    }
    Ok(())
}

fn created(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    user_id: i64,
) -> Result<Team, StoreError> {
    let team = get(tx, user_id)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "team",
        user_id,
        "team.created",
        &json!({
            "name": team.name,
            "sort": team.sort,
            "duty": team.duty,
            "members": team.members.iter().map(|m| m.user_id).collect::<Vec<_>>(),
            "areas": team.areas.iter().map(|a| a.context_id).collect::<Vec<_>>(),
        }),
    )?;
    Ok(team)
}

pub fn create_human(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    new: NewHumanTeam,
) -> Result<Team, StoreError> {
    require_owner(actor)?;
    let name = comments::clean_mention_name(&new.name)?;
    let description = clean_description(&new.description)?;
    let members = check_members(tx, &new.members)?;
    // Role `agent` without a password: nobody can sign in as it.
    let user = auth::insert_user(tx, now, Some(actor.user_id), &name, Role::Agent, None)?;
    tx.execute(
        "INSERT INTO human_team (user_id, description, duty, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?4)",
        params![user.id, description, new.duty.as_str(), now],
    )?;
    set_members(tx, user.id, &members)?;
    set_areas(tx, now, actor, user.id, &new.areas)?;
    created(tx, now, actor, user.id)
}

/// Registers an agent as a team, with its areas. Like
/// [`agents::create_agent`], which it uses, but the name must be mentionable.
pub fn create_agent(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    new: NewAgent,
    duty: Duty,
    areas: &[i64],
) -> Result<Team, StoreError> {
    require_owner(actor)?;
    match (new.user_id, new.name.as_deref()) {
        (Some(id), None) => {
            comments::clean_mention_name(&auth::get_user(tx, id)?.name)?;
        }
        (None, Some(name)) => {
            comments::clean_mention_name(name)?;
        }
        // Refused by the registry.
        _ => {}
    }
    let agent = agents::create_agent(tx, now, actor, new)?;
    tx.execute(
        "UPDATE agent SET duty = ?1 WHERE id = ?2",
        params![duty.as_str(), agent.id],
    )?;
    set_areas(tx, now, actor, agent.user_id, areas)?;
    created(tx, now, actor, agent.user_id)
}

pub fn update(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    user_id: i64,
    patch: TeamPatch,
) -> Result<Team, StoreError> {
    require_owner(actor)?;
    find(tx, &Named::Id(user_id))?;
    let before = get(tx, user_id)?;
    if before.sort == TeamSort::Agent && (patch.name.is_some() || patch.members.is_some()) {
        return Err(invalid("an agent team has no members and keeps its name"));
    }
    if let Some(enabled) = patch.enabled {
        match before.agent_id {
            Some(agent) => {
                agents::set_enabled(tx, now, actor, agent, enabled)?;
            }
            // Cards given to the person go to this team.
            None if before.personal && !enabled => {
                return Err(invalid("a person's own team cannot be switched off"));
            }
            None => auth::set_user_disabled(tx, user_id, !enabled)?,
        }
    }

    if let Some(name) = patch.name.as_deref() {
        let name = if name.trim() == before.name {
            before.name.clone()
        } else {
            comments::clean_mention_name(name)?
        };
        tx.execute(
            "UPDATE user SET name = ?1 WHERE id = ?2 AND name <> ?1 COLLATE BINARY",
            params![name, user_id],
        )
        .map_err(|err| refusal(err, || format!("a user named {name} already exists")))?;
    }
    if let Some(description) = patch.description.as_deref() {
        match before.agent_id {
            Some(agent) => {
                let patch = AgentPatch {
                    description: Some(description.to_string()),
                    ..AgentPatch::default()
                };
                agents::update_agent(tx, now, actor, agent, patch)?;
            }
            None => {
                tx.execute(
                    "UPDATE human_team SET description = ?1 WHERE user_id = ?2",
                    params![clean_description(description)?, user_id],
                )?;
            }
        }
    }
    if let Some(duty) = patch.duty {
        let sql = match before.sort {
            TeamSort::Agent => "UPDATE agent SET duty = ?1 WHERE user_id = ?2",
            TeamSort::Human => "UPDATE human_team SET duty = ?1 WHERE user_id = ?2",
        };
        tx.execute(sql, params![duty.as_str(), user_id])?;
    }
    if let Some(members) = &patch.members {
        // Cards given to the person go to this team, so it stays theirs alone.
        let person: Option<i64> = tx.query_row(
            "SELECT (SELECT personal_of FROM human_team WHERE user_id = ?1)",
            [user_id],
            |row| row.get(0),
        )?;
        if person.is_some_and(|person| members.is_empty() || members.iter().any(|m| *m != person)) {
            return Err(invalid(
                "a person's own team has that person and no one else",
            ));
        }
        // A member disabled since they joined may stay.
        let kept: BTreeSet<i64> = before.members.iter().map(|m| m.user_id).collect();
        let added: Vec<i64> = members
            .iter()
            .copied()
            .filter(|id| !kept.contains(id))
            .collect();
        check_members(tx, &added)?;
        set_members(tx, user_id, &members.iter().copied().collect())?;
    }
    if let Some(areas) = &patch.areas {
        set_areas(tx, now, actor, user_id, areas)?;
    }

    let after = get(tx, user_id)?;
    let changes = changes(&before, &after);
    if changes.is_empty() {
        return Ok(after);
    }
    if after.sort == TeamSort::Human {
        tx.execute(
            "UPDATE human_team SET updated = ?1 WHERE user_id = ?2",
            params![now, user_id],
        )?;
    }
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "team",
        user_id,
        "team.updated",
        &json!({ "changes": changes }),
    )?;
    Ok(after)
}

/// Cards of the team that are not finished or canceled.
pub fn open_cards(conn: &Connection, user_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM issue i JOIN \"column\" c ON c.id = i.column_id
         WHERE i.assignee_id = ?1 AND i.archived = 0
           AND c.state_type NOT IN ('completed', 'canceled')",
        [user_id],
        |row| row.get(0),
    )?)
}

/// Removes a team of people: its members leave it and its areas are released.
/// The row and its user stay, so finished cards still say who had them.
pub fn remove_human(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    user_id: i64,
) -> Result<(), StoreError> {
    require_owner(actor)?;
    find(tx, &Named::Id(user_id))?;
    let team = get(tx, user_id)?;
    if team.sort == TeamSort::Agent {
        return Err(invalid("an agent team is deleted with its agent"));
    }
    if team.personal {
        return Err(invalid("a person's own team cannot be deleted"));
    }
    let open = open_cards(tx, user_id)?;
    if open > 0 {
        return Err(Rejection::Conflict(format!(
            "the team has {open} open card(s); give them to another team first"
        ))
        .into());
    }
    set_areas(tx, now, actor, user_id, &[])?;
    set_members(tx, user_id, &BTreeSet::new())?;
    tx.execute(
        "UPDATE human_team SET removed = ?1, updated = ?1 WHERE user_id = ?2",
        params![now, user_id],
    )?;
    auth::set_user_disabled(tx, user_id, true)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "team",
        user_id,
        "team.deleted",
        &json!({ "name": team.name }),
    )
}

fn changes(before: &Team, after: &Team) -> Map<String, Value> {
    let members = |t: &Team| t.members.iter().map(|m| m.user_id).collect::<BTreeSet<_>>();
    let areas = |t: &Team| {
        t.areas
            .iter()
            .map(|a| a.context_id)
            .collect::<BTreeSet<_>>()
    };
    let mut out = Map::new();
    let mut record = |field: &str, from: Value, to: Value| {
        if from != to {
            out.insert(field.into(), json!({ "from": from, "to": to }));
        }
    };
    record("name", json!(before.name), json!(after.name));
    record("duty", json!(before.duty), json!(after.duty));
    record("enabled", json!(before.enabled), json!(after.enabled));
    record("members", json!(members(before)), json!(members(after)));
    record("areas", json!(areas(before)), json!(areas(after)));
    if before.description != after.description {
        // Free text, like an agent's: the event only says it changed.
        out.insert("description".into(), json!({ "changed": true }));
    }
    out
}
