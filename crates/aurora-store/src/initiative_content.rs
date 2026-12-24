//! What an initiative holds besides its name and text: requirements (open
//! questions are the requirements of kind `question`), links to other
//! initiatives of the project, and the approval of a sketch.
//!
//! An agent may change these while the initiative is a sketch or was never one;
//! after a sketch has been approved only people do. Documents are linked through
//! [`crate::documents`].
//!
//! An initiative that is an idea is changed through [`crate::ideas`], under its
//! rules: an agent only while it is a draft or proposed.

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::ideas::{
    self, AuthorKind, LinkKind, MAX_REQUIREMENT_CHARS, NewRequirement, RequirementKind,
    RequirementPatch, RequirementStatus, Stage, may_approve,
};
use crate::initiatives::{
    Initiative, InitiativePatch, InitiativeStatus, InitiativeView, find, update_initiative, view_of,
};
use crate::projects::{Rejection, conflict, emit, get_project, invalid, not_found, refusal};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitiativeRequirement {
    pub id: i64,
    pub text: String,
    pub kind: RequirementKind,
    pub status: RequirementStatus,
    pub author_id: i64,
    pub author_kind: AuthorKind,
    pub created: i64,
    pub updated: i64,
}

/// A link as stored; `from` and `to` are initiative ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InitiativeLink {
    pub id: i64,
    pub kind: LinkKind,
    pub from: i64,
    pub to: i64,
}

const REQUIREMENT_SELECT: &str =
    "SELECT id, text, kind, status, author_id, author_kind, created, updated
     FROM initiative_requirement";

fn requirement_row(row: &Row<'_>) -> rusqlite::Result<InitiativeRequirement> {
    Ok(InitiativeRequirement {
        id: row.get(0)?,
        text: row.get(1)?,
        kind: row.get(2)?,
        status: row.get(3)?,
        author_id: row.get(4)?,
        author_kind: row.get(5)?,
        created: row.get(6)?,
        updated: row.get(7)?,
    })
}

const LINK_SELECT: &str = "SELECT id, kind, from_initiative, to_initiative FROM initiative_link";

fn link_row(row: &Row<'_>) -> rusqlite::Result<InitiativeLink> {
    Ok(InitiativeLink {
        id: row.get(0)?,
        kind: row.get(1)?,
        from: row.get(2)?,
        to: row.get(3)?,
    })
}

pub(crate) fn requirements(
    conn: &Connection,
    initiative_id: i64,
) -> Result<Vec<InitiativeRequirement>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "{REQUIREMENT_SELECT} WHERE initiative_id = ?1 ORDER BY position, id"
    ))?;
    let found = stmt
        .query_map([initiative_id], requirement_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(found)
}

/// Links from and to the initiative.
pub(crate) fn links(
    conn: &Connection,
    initiative_id: i64,
) -> Result<Vec<InitiativeLink>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "{LINK_SELECT} WHERE from_initiative = ?1 OR to_initiative = ?1 ORDER BY id"
    ))?;
    let found = stmt
        .query_map([initiative_id], link_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(found)
}

fn forbidden(reason: &str) -> StoreError {
    Rejection::Forbidden(reason.to_string()).into()
}

/// Only the owner or an approver of the project, never an agent.
pub(crate) fn check_approval(
    conn: &Connection,
    actor: &Principal,
    project_id: i64,
) -> Result<(), StoreError> {
    if actor.role == Role::Agent {
        return Err(forbidden("an agent can never approve or drop a sketch"));
    }
    if may_approve(conn, actor, project_id)? {
        Ok(())
    } else {
        Err(forbidden(
            "only the owner or an approver of this project can approve or drop a sketch",
        ))
    }
}

/// Refuses an agent that wants to change an initiative whose sketch was approved.
pub(crate) fn check_edit(actor: &Principal, initiative: &Initiative) -> Result<(), StoreError> {
    let approved =
        initiative.approved_version.is_some() && initiative.status != InitiativeStatus::Proposed;
    if actor.role == Role::Agent && approved {
        Err(forbidden(
            "an agent cannot change what was approved: this initiative is past its sketch",
        ))
    } else {
        Ok(())
    }
}

/// Approves a sketch, which makes it `planned`. Approving an initiative that was
/// approved and edited since records the new version. Refused when `version` is
/// given and the initiative was edited since the caller read it, and for an
/// initiative that never was a sketch.
pub fn approve_initiative(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    version: Option<i64>,
) -> Result<InitiativeView, StoreError> {
    let project = get_project(tx, project_key)?;
    let current = find(tx, project.id, id)?;
    check_approval(tx, actor, project.id)?;
    if let Some(version) = version
        && version != current.version
    {
        return Err(conflict(format!(
            "the initiative is at version {}, not {version}",
            current.version
        )));
    }
    // Past its approval an idea takes a new one only while it is `approved`,
    // which `move_stage` decides.
    if let Some(idea) = ideas::of_initiative(tx, id)?
        && !matches!(idea.stage, Stage::Draft | Stage::Proposed | Stage::Dropped)
    {
        if idea.approved_version != Some(idea.version) {
            let wanted = ideas::StageMove {
                stage: Stage::Approved,
                version,
            };
            ideas::move_stage(tx, now, actor, project_key, idea.number, wanted)?;
        }
        return view_of(tx, project.id, id, now);
    }
    match current.status {
        InitiativeStatus::Proposed => {
            let patch = InitiativePatch {
                status: Some(InitiativeStatus::Planned),
                ..InitiativePatch::default()
            };
            update_initiative(tx, now, actor, project_key, id, patch)
        }
        InitiativeStatus::Canceled => Err(conflict("a canceled initiative cannot be approved")),
        _ if current.approved_version.is_none() => Err(conflict("the initiative is not a sketch")),
        _ => {
            if current.approved_version != Some(current.version) {
                tx.execute(
                    "UPDATE initiative SET approved_version = version, updated = ?1 WHERE id = ?2",
                    [now, id],
                )?;
                record_approval(tx, now, actor, project.id, id, current.version)?;
            }
            view_of(tx, project.id, id, now)
        }
    }
}

pub(crate) fn record_approval(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    id: i64,
    version: i64,
) -> Result<(), StoreError> {
    emit(
        tx,
        now,
        actor,
        project_id,
        "initiative",
        id,
        "initiative.approved",
        &json!({ "version": version }),
    )?;
    crate::idea_planner::adopt_approved(tx, now, actor, project_id, id)
}

// ---- requirements ----

fn check_text(text: &str) -> Result<(), StoreError> {
    if !text.trim().is_empty() && text.chars().count() <= MAX_REQUIREMENT_CHARS {
        Ok(())
    } else {
        Err(invalid(format!(
            "requirement text must be 1-{MAX_REQUIREMENT_CHARS} characters and not blank"
        )))
    }
}

fn find_requirement(
    conn: &Connection,
    initiative_id: i64,
    id: i64,
) -> Result<InitiativeRequirement, StoreError> {
    conn.query_row(
        &format!("{REQUIREMENT_SELECT} WHERE id = ?1 AND initiative_id = ?2"),
        [id, initiative_id],
        requirement_row,
    )
    .optional()?
    .ok_or_else(|| not_found("requirement"))
}

fn bump(tx: &Transaction<'_>, now: i64, initiative_id: i64) -> Result<i64, StoreError> {
    Ok(tx.query_row(
        "UPDATE initiative SET version = version + 1, updated = ?1 WHERE id = ?2
         RETURNING version",
        [now, initiative_id],
        |row| row.get(0),
    )?)
}

fn record(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    initiative: &Initiative,
    kind: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    emit(
        tx,
        now,
        actor,
        initiative.project_id,
        "initiative",
        initiative.id,
        kind,
        payload,
    )
}

/// Whether the actor may change the initiative: the idea's rule if it is one.
fn check_change(
    conn: &Connection,
    actor: &Principal,
    initiative: &Initiative,
) -> Result<(), StoreError> {
    match ideas::of_initiative(conn, initiative.id)? {
        Some(idea) => ideas::check_edit(actor, &idea),
        None => check_edit(actor, initiative),
    }
}

fn editable(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<Initiative, StoreError> {
    let project = get_project(conn, project_key)?;
    let initiative = find(conn, project.id, id)?;
    check_change(conn, actor, &initiative)?;
    Ok(initiative)
}

/// The number of the idea the initiative of the project is, if it is one.
fn idea_number(conn: &Connection, project_key: &str, id: i64) -> Result<Option<i64>, StoreError> {
    let project = get_project(conn, project_key)?;
    find(conn, project.id, id)?;
    Ok(ideas::of_initiative(conn, id)?.map(|idea| idea.number))
}

pub fn add_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    new: NewRequirement,
) -> Result<InitiativeRequirement, StoreError> {
    check_text(&new.text)?;
    if let Some(number) = idea_number(tx, project_key, id)? {
        let added = ideas::add_requirement(tx, now, actor, project_key, number, new)?;
        return find_requirement(tx, id, added.id);
    }
    let initiative = editable(tx, actor, project_key, id)?;
    let status = new.status.unwrap_or(RequirementStatus::Open);
    let (requirement_id, _) =
        insert_requirement(tx, now, actor, &initiative, &new.text, new.kind, status)?;
    find_requirement(tx, id, requirement_id)
}

/// Stores a new requirement, last in the list, without any check. Returns its
/// id and the new version.
pub(crate) fn insert_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    initiative: &Initiative,
    text: &str,
    kind: RequirementKind,
    status: RequirementStatus,
) -> Result<(i64, i64), StoreError> {
    let author = AuthorKind::of(actor);
    tx.execute(
        "INSERT INTO initiative_requirement
             (initiative_id, text, kind, status, author_id, author_kind, created, updated, position)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7,
             (SELECT COALESCE(MAX(position), 0) + 1 FROM initiative_requirement
              WHERE initiative_id = ?1))",
        params![
            initiative.id,
            text,
            kind,
            status,
            actor.user_id,
            author,
            now
        ],
    )?;
    let requirement_id = tx.last_insert_rowid();
    let version = bump(tx, now, initiative.id)?;
    record(
        tx,
        now,
        actor,
        initiative,
        "initiative.requirement_added",
        &json!({
            "version": version,
            "requirement_id": requirement_id,
            "text": text,
            "kind": kind,
            "status": status,
        }),
    )?;
    Ok((requirement_id, version))
}

#[allow(clippy::too_many_arguments)]
pub fn update_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    requirement_id: i64,
    patch: RequirementPatch,
) -> Result<InitiativeRequirement, StoreError> {
    if let Some(number) = idea_number(tx, project_key, id)? {
        ideas::update_requirement(tx, now, actor, project_key, number, requirement_id, patch)?;
        return find_requirement(tx, id, requirement_id);
    }
    let initiative = editable(tx, actor, project_key, id)?;
    let current = find_requirement(tx, id, requirement_id)?;
    let text = patch.text.unwrap_or_else(|| current.text.clone());
    check_text(&text)?;
    let kind = patch.kind.unwrap_or(current.kind);
    let status = patch.status.unwrap_or(current.status);
    let mut changes = Map::new();
    if text != current.text {
        changes.insert("text".into(), json!({ "from": current.text, "to": text }));
    }
    if kind != current.kind {
        changes.insert("kind".into(), json!({ "from": current.kind, "to": kind }));
    }
    if status != current.status {
        changes.insert(
            "status".into(),
            json!({ "from": current.status, "to": status }),
        );
    }
    if changes.is_empty() {
        return Ok(current);
    }
    write_requirement(
        tx,
        now,
        actor,
        &initiative,
        requirement_id,
        (&text, kind, status),
        &changes,
    )?;
    find_requirement(tx, id, requirement_id)
}

/// Stores the changed values of a requirement and returns the new version.
pub(crate) fn write_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    initiative: &Initiative,
    requirement_id: i64,
    (text, kind, status): (&str, RequirementKind, RequirementStatus),
    changes: &Map<String, Value>,
) -> Result<i64, StoreError> {
    tx.execute(
        "UPDATE initiative_requirement SET text = ?1, kind = ?2, status = ?3, updated = ?4
         WHERE id = ?5",
        params![text, kind, status, now, requirement_id],
    )?;
    let version = bump(tx, now, initiative.id)?;
    record(
        tx,
        now,
        actor,
        initiative,
        "initiative.requirement_updated",
        &json!({ "version": version, "requirement_id": requirement_id, "changes": changes }),
    )?;
    Ok(version)
}

/// Swaps a requirement with the one above (`up`) or below it and returns the
/// requirements in their order. At the end of the list nothing changes.
pub fn move_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    requirement_id: i64,
    up: bool,
) -> Result<Vec<InitiativeRequirement>, StoreError> {
    if let Some(number) = idea_number(tx, project_key, id)? {
        ideas::move_requirement(tx, now, actor, project_key, number, requirement_id, up)?;
        return requirements(tx, id);
    }
    let initiative = editable(tx, actor, project_key, id)?;
    swap_requirement(tx, now, actor, &initiative, requirement_id, up)?;
    requirements(tx, id)
}

/// The swap itself: the other requirement and the new version, or `None` at the
/// end of the list.
pub(crate) fn swap_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    initiative: &Initiative,
    requirement_id: i64,
    up: bool,
) -> Result<Option<(i64, i64)>, StoreError> {
    let ordered = requirements(tx, initiative.id)?;
    let Some(at) = ordered.iter().position(|r| r.id == requirement_id) else {
        return Err(not_found("requirement"));
    };
    let beside = if up { at.checked_sub(1) } else { Some(at + 1) };
    let Some(other) = beside.and_then(|index| ordered.get(index)) else {
        return Ok(None);
    };
    let position = |row: i64| -> rusqlite::Result<i64> {
        tx.query_row(
            "SELECT position FROM initiative_requirement WHERE id = ?1",
            [row],
            |r| r.get(0),
        )
    };
    let own = position(requirement_id)?;
    let theirs = position(other.id)?;
    for (row, to) in [(requirement_id, theirs), (other.id, own)] {
        tx.execute(
            "UPDATE initiative_requirement SET position = ?1, updated = ?2 WHERE id = ?3",
            [to, now, row],
        )?;
    }
    let version = bump(tx, now, initiative.id)?;
    record(
        tx,
        now,
        actor,
        initiative,
        "initiative.requirement_moved",
        &json!({
            "version": version,
            "requirement_id": requirement_id,
            "swapped_with": other.id,
        }),
    )?;
    Ok(Some((other.id, version)))
}

pub fn remove_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    requirement_id: i64,
) -> Result<(), StoreError> {
    if let Some(number) = idea_number(tx, project_key, id)? {
        return ideas::remove_requirement(tx, now, actor, project_key, number, requirement_id);
    }
    let initiative = editable(tx, actor, project_key, id)?;
    let current = find_requirement(tx, id, requirement_id)?;
    delete_requirement(
        tx,
        now,
        actor,
        &initiative,
        (requirement_id, &current.text, current.kind, current.status),
    )?;
    Ok(())
}

/// Removes a requirement and returns the new version.
pub(crate) fn delete_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    initiative: &Initiative,
    (requirement_id, text, kind, status): (i64, &str, RequirementKind, RequirementStatus),
) -> Result<i64, StoreError> {
    tx.execute(
        "DELETE FROM initiative_requirement WHERE id = ?1",
        [requirement_id],
    )?;
    let version = bump(tx, now, initiative.id)?;
    record(
        tx,
        now,
        actor,
        initiative,
        "initiative.requirement_removed",
        &json!({
            "version": version,
            "requirement_id": requirement_id,
            "text": text,
            "kind": kind,
            "status": status,
        }),
    )?;
    Ok(version)
}

// ---- links ----

/// Whether `from` leads to `to` over links of this kind.
pub(crate) fn reaches(
    conn: &Connection,
    kind: LinkKind,
    from: i64,
    to: i64,
) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "WITH RECURSIVE reached (id) AS (
                 SELECT ?1
                 UNION
                 SELECT l.to_initiative FROM initiative_link l
                 JOIN reached r ON l.from_initiative = r.id
                 WHERE l.kind = ?2
             )
             SELECT 1 FROM reached WHERE id = ?3",
            params![from, kind, to],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Links initiative `id` to `to` of the same project. Refused: a link to itself
/// (invalid), one that exists already, and one that would close a cycle in a
/// kind that forbids it (both conflicts).
pub fn add_link(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    kind: LinkKind,
    to: i64,
) -> Result<InitiativeLink, StoreError> {
    let project = get_project(tx, project_key)?;
    let source = find(tx, project.id, id)?;
    let target = find(tx, project.id, to).map_err(|err| match err {
        StoreError::Rejected(_) => invalid(format!(
            "initiative {to} not found in project {}",
            project.key
        )),
        other => other,
    })?;
    if source.id == target.id {
        return Err(invalid("an initiative cannot be linked to itself"));
    }
    let ends = (ideas::of_initiative(tx, id)?, ideas::of_initiative(tx, to)?);
    if let (Some(a), Some(b)) = ends {
        let link = ideas::add_link(tx, now, actor, project_key, a.number, kind, b.number)?;
        let (from, to) = if kind.is_symmetric() && id > to {
            (to, id)
        } else {
            (id, to)
        };
        return Ok(InitiativeLink {
            id: link.id,
            kind,
            from,
            to,
        });
    }
    // A link says something about both.
    check_change(tx, actor, &source)?;
    check_change(tx, actor, &target)?;
    if kind.forbids_cycles() && reaches(tx, kind, to, id)? {
        return Err(conflict(format!(
            "initiative {to} already leads to initiative {id} by {} links, so this link would \
             close a cycle",
            kind.as_str()
        )));
    }
    let (from, to) = if kind.is_symmetric() && id > to {
        (to, id)
    } else {
        (id, to)
    };
    let id = insert_link(
        tx,
        now,
        actor,
        &source,
        kind,
        (from, to),
        "the initiatives are already linked that way",
    )?;
    Ok(InitiativeLink { id, kind, from, to })
}

/// Stores a link whose ends are checked and in their stored order.
pub(crate) fn insert_link(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    source: &Initiative,
    kind: LinkKind,
    (from, to): (i64, i64),
    taken: &str,
) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO initiative_link (kind, from_initiative, to_initiative, created, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![kind, from, to, now, actor.user_id],
    )
    .map_err(|err| refusal(err, || taken.to_string()))?;
    let link = InitiativeLink {
        id: tx.last_insert_rowid(),
        kind,
        from,
        to,
    };
    record(
        tx,
        now,
        actor,
        source,
        "initiative.link_added",
        &json!(link),
    )?;
    Ok(link.id)
}

/// Removes a link from or to the initiative; any other link is not found.
pub fn remove_link(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    link_id: i64,
) -> Result<(), StoreError> {
    let initiative = editable(tx, actor, project_key, id)?;
    let link = tx
        .query_row(
            &format!(
                "{LINK_SELECT} WHERE id = ?1 AND (from_initiative = ?2 OR to_initiative = ?2)"
            ),
            [link_id, id],
            link_row,
        )
        .optional()?
        .ok_or_else(|| not_found("link"))?;
    let other = if link.from == id { link.to } else { link.from };
    if let Some(number) = idea_number(tx, project_key, id)?
        && ideas::of_initiative(tx, other)?.is_some()
    {
        return ideas::remove_link(tx, now, actor, project_key, number, link_id);
    }
    check_change(tx, actor, &find(tx, initiative.project_id, other)?)?;
    delete_link(tx, now, actor, &initiative, link_id)
}

/// Removes a link the caller found on the initiative.
pub(crate) fn delete_link(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    initiative: &Initiative,
    link_id: i64,
) -> Result<(), StoreError> {
    let link = tx.query_row(&format!("{LINK_SELECT} WHERE id = ?1"), [link_id], link_row)?;
    tx.execute("DELETE FROM initiative_link WHERE id = ?1", [link_id])?;
    record(
        tx,
        now,
        actor,
        initiative,
        "initiative.link_removed",
        &json!(link),
    )
}
