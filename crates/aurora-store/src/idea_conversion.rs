//! The one-time move of every idea into an initiative, run inside the schema
//! migration's transaction. It writes the same events a person's changes would,
//! so the history check holds afterwards, but never `initiative.completed`:
//! nothing is finished by being moved, and that event starts rules, workflows
//! and checks.
//!
//! An idea that already has an initiative (an accepted proposal made one) moves
//! into it; the others get a new one. Requirements and links between ideas keep
//! their ids, which proposals, cards and the tools refer to, so initiative rows
//! that hold one of those ids get a new one.

use std::collections::{BTreeSet, HashSet};

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::ideas::{Stage, free_name, initiative_state, shown_status};
use crate::initiatives::settle_completion;
use crate::projects::append_event;

struct Old {
    id: i64,
    project_id: i64,
    number: i64,
    title: String,
    body: String,
    stage: Stage,
    version: i64,
    approved_version: Option<i64>,
    created: i64,
    updated: i64,
}

fn event(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    entity: (&str, i64),
    kind: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    append_event(tx, now, None, Some(project_id), entity, kind, payload)
}

pub(crate) fn run(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let now: i64 = tx.query_row(
        "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)",
        [],
        |r| r.get(0),
    )?;
    free_requirement_ids(tx, now)?;
    free_link_ids(tx, now)?;
    let ideas = tx
        .prepare(
            "SELECT id, project_id, number, title, body, stage, version, approved_version,
                    created, updated
             FROM idea_record ORDER BY project_id, number",
        )?
        .query_map([], |r| {
            Ok(Old {
                id: r.get(0)?,
                project_id: r.get(1)?,
                number: r.get(2)?,
                title: r.get(3)?,
                body: r.get(4)?,
                stage: r.get(5)?,
                version: r.get(6)?,
                approved_version: r.get(7)?,
                created: r.get(8)?,
                updated: r.get(9)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    // Those that have an initiative first, so that no new name takes theirs.
    let mut taken = HashSet::new();
    let mut fresh = Vec::new();
    for idea in &ideas {
        let had: Option<i64> = tx
            .query_row(
                "SELECT p.initiative_id FROM idea_proposal p
                 JOIN initiative n ON n.id = p.initiative_id
                 WHERE p.idea_id = ?1 AND p.accepted IS NOT NULL AND n.project_id = ?2
                 ORDER BY p.id DESC LIMIT 1",
                [idea.id, idea.project_id],
                |r| r.get(0),
            )
            .optional()?;
        match had {
            Some(id) if taken.insert(id) => merge(tx, now, idea, id)?,
            _ => fresh.push(idea),
        }
    }
    for idea in fresh {
        create(tx, now, idea)?;
    }
    for idea in &ideas {
        requirements(tx, now, idea)?;
    }
    links(tx, now)?;
    documents(tx, now)?;
    // Last, when every stage and card is where it will stay.
    let initiatives = tx
        .prepare("SELECT id FROM initiative ORDER BY id")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in initiatives {
        settle_completion(tx, now, id)?;
    }
    tx.execute_batch(include_str!(
        "../migrations/0104_ideas_into_initiatives_finish.sql"
    ))?;
    Ok(())
}

fn attach(tx: &Transaction<'_>, idea: &Old, initiative: i64, name: &str) -> Result<(), StoreError> {
    let kept = (name != idea.title).then_some(&idea.title);
    tx.execute(
        "UPDATE idea_record SET initiative_id = ?1, kept_title = ?2 WHERE id = ?3",
        params![initiative, kept, idea.id],
    )?;
    Ok(())
}

fn create(tx: &Transaction<'_>, now: i64, idea: &Old) -> Result<(), StoreError> {
    let name = free_name(tx, idea.project_id, &idea.title, idea.number, None)?;
    let (status, sketch) = initiative_state(idea.stage, idea.approved_version.is_some());
    tx.execute(
        "INSERT INTO initiative (project_id, name, description, status, sketch, version,
             approved_version, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            idea.project_id,
            name,
            idea.body,
            status,
            sketch,
            idea.version,
            idea.approved_version,
            idea.created,
            idea.updated
        ],
    )?;
    let id = tx.last_insert_rowid();
    event(
        tx,
        now,
        idea.project_id,
        ("initiative", id),
        "initiative.created",
        &json!({ "name": name, "status": shown_status(status, sketch), "target_date": null }),
    )?;
    attach(tx, idea, id, &name)
}

/// The initiative keeps its name and gets the idea's text, with what it said
/// before below. A status of paused, completed or canceled was set by a person
/// and stays, whatever the idea's stage says; any other follows the stage.
fn merge(tx: &Transaction<'_>, now: i64, idea: &Old, id: i64) -> Result<(), StoreError> {
    let (name, old, stage, held, held_sketch): (String, String, String, String, bool) = tx
        .query_row(
            "SELECT name, description, stage, status, sketch FROM initiative WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
    let body = match (idea.body.is_empty(), old.is_empty()) {
        (_, true) => idea.body.clone(),
        (true, false) => old.clone(),
        (false, false) => format!("{}\n\n{old}", idea.body),
    };
    let (status, sketch) = match held.as_str() {
        "paused" | "completed" | "canceled" => (held.as_str(), held_sketch),
        _ => initiative_state(idea.stage, idea.approved_version.is_some()),
    };
    tx.execute(
        "UPDATE initiative SET description = ?1, status = ?2, sketch = ?3, version = ?4,
             approved_version = ?5, updated = ?6
         WHERE id = ?7",
        params![
            body,
            status,
            sketch,
            idea.version,
            idea.approved_version,
            idea.updated,
            id
        ],
    )?;
    let mut changes = Map::new();
    if body != old {
        changes.insert("description".into(), json!({ "from": old, "to": body }));
    }
    let shown = shown_status(status, sketch);
    if shown != stage {
        changes.insert("status".into(), json!({ "from": stage, "to": shown }));
    }
    if !changes.is_empty() {
        event(
            tx,
            now,
            idea.project_id,
            ("initiative", id),
            "initiative.updated",
            &json!({ "changes": changes }),
        )?;
    }
    attach(tx, idea, id, &name)
}

struct Held {
    id: i64,
    initiative: i64,
    project_id: i64,
    version: i64,
    text: String,
    kind: String,
    status: String,
}

/// Gives initiative requirements that hold an id of an idea requirement a new
/// one. The history can only add at the end of a list, so such an initiative's
/// list is taken off and put back in order.
fn free_requirement_ids(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    let clashing = tx
        .prepare(
            "SELECT DISTINCT initiative_id FROM initiative_requirement
             WHERE id IN (SELECT id FROM idea_requirement) ORDER BY initiative_id",
        )?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let idea_ids = tx
        .prepare("SELECT id FROM idea_requirement")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<BTreeSet<_>, _>>()?;
    let mut next: i64 = tx.query_row(
        "SELECT max(COALESCE((SELECT max(id) FROM idea_requirement), 0),
                    COALESCE((SELECT max(id) FROM initiative_requirement), 0))",
        [],
        |r| r.get(0),
    )?;
    for initiative in clashing {
        let held = tx
            .prepare(
                "SELECT q.id, q.initiative_id, n.project_id, n.version, q.text, q.kind, q.status
                 FROM initiative_requirement q JOIN initiative n ON n.id = q.initiative_id
                 WHERE q.initiative_id = ?1 ORDER BY q.position, q.id",
            )?
            .query_map([initiative], |r| {
                Ok(Held {
                    id: r.get(0)?,
                    initiative: r.get(1)?,
                    project_id: r.get(2)?,
                    version: r.get(3)?,
                    text: r.get(4)?,
                    kind: r.get(5)?,
                    status: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let payload = |q: &Held, id: i64| {
            json!({
                "version": q.version,
                "requirement_id": id,
                "text": q.text,
                "kind": q.kind,
                "status": q.status,
            })
        };
        for q in &held {
            event(
                tx,
                now,
                q.project_id,
                ("initiative", q.initiative),
                "initiative.requirement_removed",
                &payload(q, q.id),
            )?;
        }
        for q in &held {
            let id = if idea_ids.contains(&q.id) {
                next += 1;
                tx.execute(
                    "UPDATE initiative_requirement SET id = ?1 WHERE id = ?2",
                    [next, q.id],
                )?;
                next
            } else {
                q.id
            };
            event(
                tx,
                now,
                q.project_id,
                ("initiative", q.initiative),
                "initiative.requirement_added",
                &payload(q, id),
            )?;
        }
    }
    Ok(())
}

fn free_link_ids(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    let held = tx
        .prepare(
            "SELECT l.id, l.kind, l.from_initiative, l.to_initiative, n.project_id
             FROM initiative_link l JOIN initiative n ON n.id = l.from_initiative
             WHERE l.id IN (SELECT id FROM idea_link) ORDER BY l.id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut next: i64 = tx.query_row(
        "SELECT max(COALESCE((SELECT max(id) FROM idea_link), 0),
                    COALESCE((SELECT max(id) FROM initiative_link), 0))",
        [],
        |r| r.get(0),
    )?;
    for (id, kind, from, to, project_id) in held {
        next += 1;
        tx.execute(
            "UPDATE initiative_link SET id = ?1 WHERE id = ?2",
            [next, id],
        )?;
        for (event_kind, id) in [
            ("initiative.link_removed", id),
            ("initiative.link_added", next),
        ] {
            event(
                tx,
                now,
                project_id,
                ("initiative", from),
                event_kind,
                &json!({ "id": id, "kind": kind, "from": from, "to": to }),
            )?;
        }
    }
    Ok(())
}

/// The idea's requirements go after any the initiative already has.
fn requirements(tx: &Transaction<'_>, now: i64, idea: &Old) -> Result<(), StoreError> {
    let initiative: i64 = tx.query_row(
        "SELECT initiative_id FROM idea_record WHERE id = ?1",
        [idea.id],
        |r| r.get(0),
    )?;
    let base: i64 = tx.query_row(
        "SELECT COALESCE(MAX(position), 0) FROM initiative_requirement WHERE initiative_id = ?1",
        [initiative],
        |r| r.get(0),
    )?;
    let ids = tx
        .prepare("SELECT id FROM idea_requirement WHERE idea_id = ?1 ORDER BY position, id")?
        .query_map([idea.id], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for (place, id) in (base + 1..).zip(ids) {
        tx.execute(
            "INSERT INTO initiative_requirement (id, initiative_id, text, kind, status, position,
                 author_id, author_kind, created, updated)
             SELECT id, ?1, text, kind, status, ?2, author_id, author_kind, created, updated
             FROM idea_requirement WHERE id = ?3",
            [initiative, place, id],
        )?;
        let (text, kind, status): (String, String, String) = tx.query_row(
            "SELECT text, kind, status FROM initiative_requirement WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        event(
            tx,
            now,
            idea.project_id,
            ("initiative", initiative),
            "initiative.requirement_added",
            &json!({
                "version": idea.version,
                "requirement_id": id,
                "text": text,
                "kind": kind,
                "status": status,
            }),
        )?;
    }
    Ok(())
}

fn links(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    let old = tx
        .prepare(
            "SELECT l.id, l.kind, f.initiative_id, t.initiative_id, f.project_id,
                    l.created, l.created_by
             FROM idea_link l
             JOIN idea_record f ON f.id = l.from_idea JOIN idea_record t ON t.id = l.to_idea
             ORDER BY l.id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, kind, from, to, project_id, created, created_by) in old {
        let (from, to) = if kind == "conflicts_with" && from > to {
            (to, from)
        } else {
            (from, to)
        };
        // One the initiatives already have says the same.
        let added = tx.execute(
            "INSERT OR IGNORE INTO initiative_link
                 (id, kind, from_initiative, to_initiative, created, created_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, kind, from, to, created, created_by],
        )?;
        if added > 0 {
            event(
                tx,
                now,
                project_id,
                ("initiative", from),
                "initiative.link_added",
                &json!({ "id": id, "kind": kind, "from": from, "to": to }),
            )?;
        }
    }
    Ok(())
}

fn documents(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    let old = tx
        .prepare(
            "SELECT l.document_id, r.initiative_id, r.project_id, l.created, l.created_by
             FROM idea_document l JOIN idea_record r ON r.id = l.idea_id ORDER BY l.id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (document, initiative, project_id, created, created_by) in old {
        let added = tx.execute(
            "INSERT OR IGNORE INTO document_link (document_id, initiative_id, created, created_by)
             VALUES (?1, ?2, ?3, ?4)",
            [document, initiative, created, created_by],
        )?;
        if added > 0 {
            let link_id = tx.last_insert_rowid();
            event(
                tx,
                now,
                project_id,
                ("document", document),
                "document.link_added",
                &json!({
                    "link_id": link_id,
                    "target": { "kind": "initiative", "id": initiative },
                }),
            )?;
        }
    }
    Ok(())
}
