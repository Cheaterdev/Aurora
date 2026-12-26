//! The versions of an area's instructions. A person's change is in force at
//! once. What the owning team writes waits until a person approves it, and the
//! earlier approved text stays in force meanwhile.
//!
//! `project_context.instructions` is always the text in force: everything that
//! tells a run about an area reads it there.
//!
//! # Events
//!
//! Entity kind `project_context`, in its project; the text is never in them:
//!
//! * `project_context.instructions_proposed` `{version, chars}`
//! * `project_context.instructions_approved` `{version}`

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::project_contexts::{self, ProjectContext};
use crate::projects::{Rejection, conflict, emit, get_project, not_found};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    InForce,
    /// Written by the team and not approved yet.
    Waiting,
    /// Replaced, or never approved before a newer one came.
    Past,
}

#[derive(Debug, Clone, Serialize)]
pub struct Version {
    pub version: i64,
    pub instructions: String,
    /// Absent for text from before versions were kept.
    pub by: Option<String>,
    pub created: i64,
    pub approved_by: Option<String>,
    pub state: State,
}

struct Latest {
    version: i64,
    instructions: String,
    approved: bool,
}

fn latest(conn: &Connection, context: i64) -> Result<Option<Latest>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT version, instructions, approved IS NOT NULL FROM project_context_version
             WHERE context_id = ?1 ORDER BY version DESC LIMIT 1",
            [context],
            |row| {
                Ok(Latest {
                    version: row.get(0)?,
                    instructions: row.get(1)?,
                    approved: row.get(2)?,
                })
            },
        )
        .optional()?)
}

struct NewVersion<'a> {
    context: i64,
    version: i64,
    text: &'a str,
    author: i64,
    approved_by: Option<i64>,
    approved: bool,
}

fn insert(tx: &Transaction<'_>, now: i64, new: NewVersion<'_>) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO project_context_version
             (context_id, version, instructions, author_id, created, approved_by, approved)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            new.context,
            new.version,
            new.text,
            new.author,
            now,
            new.approved_by,
            new.approved.then_some(now)
        ],
    )?;
    Ok(())
}

/// Records the text a person put in force. The caller stores it on the area and
/// logs the change.
pub(crate) fn record_in_force(
    tx: &Transaction<'_>,
    now: i64,
    person: i64,
    context: i64,
    text: &str,
) -> Result<(), StoreError> {
    let version = latest(tx, context)?.map_or(1, |latest| latest.version + 1);
    let new = NewVersion {
        context,
        version,
        text,
        author: person,
        approved_by: Some(person),
        approved: true,
    };
    insert(tx, now, new)
}

/// The owning team writes `text`. It waits for approval, unless it is the text
/// in force, which only withdraws what was waiting. Writing the newest version
/// again changes nothing.
pub(crate) fn propose(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: i64,
    context: i64,
    text: &str,
) -> Result<(), StoreError> {
    let in_force: String = tx.query_row(
        "SELECT instructions FROM project_context WHERE id = ?1",
        [context],
        |row| row.get(0),
    )?;
    let latest = latest(tx, context)?;
    if latest
        .as_ref()
        .map_or(in_force.as_str(), |latest| &latest.instructions)
        == text
    {
        return Ok(());
    }
    let version = latest.map_or(1, |latest| latest.version + 1);
    let new = NewVersion {
        context,
        version,
        text,
        author: actor.user_id,
        approved_by: None,
        // Writing the text in force back only withdraws what was waiting.
        approved: text == in_force,
    };
    insert(tx, now, new)?;
    emit(
        tx,
        now,
        actor,
        project,
        "project_context",
        context,
        "project_context.instructions_proposed",
        &json!({"version": version, "chars": text.chars().count()}),
    )
}

/// The owner puts the waiting version in force. Refused when it is no longer
/// the newest, so that what was read is what is approved. Approving a version
/// already approved changes nothing.
pub fn approve(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    context: i64,
    version: i64,
) -> Result<ProjectContext, StoreError> {
    if !project_contexts::can_manage(actor) {
        return Err(
            Rejection::Forbidden("only the owner can approve area instructions".into()).into(),
        );
    }
    let found = project_contexts::find(tx, project, context)?;
    let latest = latest(tx, context)?.ok_or_else(|| not_found("instructions version"))?;
    if latest.version != version {
        return Err(conflict(format!(
            "the instructions are at version {}, not {version}; read them again before approving",
            latest.version
        )));
    }
    if latest.approved {
        return Ok(found);
    }
    if found.archived {
        return Err(conflict("an archived context cannot be changed"));
    }
    tx.execute(
        "UPDATE project_context_version SET approved = ?1, approved_by = ?2
         WHERE context_id = ?3 AND version = ?4",
        params![now, actor.user_id, context, version],
    )?;
    tx.execute(
        "UPDATE project_context SET instructions = ?1, revision = revision + 1 WHERE id = ?2",
        params![latest.instructions, context],
    )?;
    emit(
        tx,
        now,
        actor,
        get_project(tx, project)?.id,
        "project_context",
        context,
        "project_context.instructions_approved",
        &json!({"version": version}),
    )?;
    project_contexts::find(tx, project, context)
}

/// Every version, newest first. For people and the owning team: text nobody
/// approved must not reach other agents.
pub fn list(
    conn: &Connection,
    reader: &Principal,
    project: &str,
    context: i64,
) -> Result<Vec<Version>, StoreError> {
    let found = project_contexts::find(conn, project, context)?;
    if reader.role == Role::Agent && found.team_user_id != Some(reader.user_id) {
        return Err(Rejection::Forbidden(
            "an agent reads the versions of its own team's areas only".into(),
        )
        .into());
    }
    let mut stmt = conn.prepare(
        "SELECT v.version, v.instructions, w.name, v.created, a.name, v.approved IS NOT NULL
         FROM project_context_version v
         LEFT JOIN user w ON w.id = v.author_id
         LEFT JOIN user a ON a.id = v.approved_by
         WHERE v.context_id = ?1 ORDER BY v.version DESC",
    )?;
    let rows = stmt.query_map([context], |row| {
        Ok((
            Version {
                version: row.get(0)?,
                instructions: row.get(1)?,
                by: row.get(2)?,
                created: row.get(3)?,
                approved_by: row.get(4)?,
                state: State::Past,
            },
            row.get::<_, bool>(5)?,
        ))
    })?;
    let mut versions = Vec::new();
    let mut in_force_found = false;
    for row in rows {
        let (mut version, approved) = row?;
        if approved && !in_force_found {
            version.state = State::InForce;
            in_force_found = true;
        } else if !approved && versions.is_empty() {
            version.state = State::Waiting;
        }
        versions.push(version);
    }
    Ok(versions)
}
