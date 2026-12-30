//! Turns every initiative, and with it every idea, into a top card. The
//! initiative and what hangs on it stay as they are; the card gets the text,
//! the issues as subtasks, the documents and the links. `initiative_card`
//! remembers what was made, so running it again adds only what is new.
//!
//! Every event written here is marked as imported: a moved card must not start
//! runs, rules or workflows. Rows are written directly because the ordinary
//! functions refuse some states that already exist, such as work under an idea.

use std::fmt::Write as _;

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::issues::{self, MAX_DEPTH, MAX_DESCRIPTION_CHARS};
use crate::projects::{self, ImportedOrigin, StateType, emit_as};

struct Initiative {
    id: i64,
    project_id: i64,
    project: String,
    name: String,
    description: String,
    status: String,
    stage: String,
    target_date: Option<String>,
    complete: bool,
    created: i64,
    updated: i64,
}

/// Returns how many cards were made.
pub fn convert(tx: &Transaction<'_>) -> Result<usize, StoreError> {
    let _origin = ImportedOrigin::enter();
    let now = crate::now_millis();
    let initiatives = tx
        .prepare(
            "SELECT n.id, n.project_id, p.key, n.name, n.description, n.status, n.stage,
                    n.target_date,
                    EXISTS (SELECT 1 FROM issue i JOIN \"column\" c ON c.id = i.column_id
                            WHERE i.initiative_id = n.id AND i.archived = 0
                              AND c.state_type = 'completed')
                    AND NOT EXISTS (SELECT 1 FROM issue i JOIN \"column\" c ON c.id = i.column_id
                            WHERE i.initiative_id = n.id AND i.archived = 0
                              AND c.state_type NOT IN ('completed', 'canceled')),
                    n.created, n.updated
             FROM initiative n JOIN project p ON p.id = n.project_id
             WHERE n.id NOT IN (SELECT initiative_id FROM initiative_card)
             ORDER BY n.id",
        )?
        .query_map([], |r| {
            Ok(Initiative {
                id: r.get(0)?,
                project_id: r.get(1)?,
                project: r.get(2)?,
                name: r.get(3)?,
                description: r.get(4)?,
                status: r.get(5)?,
                stage: r.get(6)?,
                target_date: r.get(7)?,
                complete: r.get(8)?,
                created: r.get(9)?,
                updated: r.get(10)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut made = Vec::new();
    for initiative in &initiatives {
        let card = create(tx, now, initiative)?;
        adopt(tx, now, initiative, card)?;
        documents(tx, now, initiative, card)?;
        made.push(initiative.id);
    }
    // After the loop, when both ends of every link have their card.
    links(tx, now, &made)?;
    Ok(made.len())
}

fn owner(tx: &Transaction<'_>) -> Result<Principal, StoreError> {
    let user_id = tx.query_row(
        "SELECT id FROM user WHERE kind = 'human' ORDER BY role <> 'owner', id LIMIT 1",
        [],
        |r| r.get(0),
    )?;
    Ok(Principal {
        user_id,
        role: Role::Owner,
        scope: Scope::Write,
    })
}

fn column(tx: &Transaction<'_>, now: i64, old: &Initiative) -> Result<i64, StoreError> {
    let wanted = if old.status == "canceled" {
        StateType::Canceled
    } else if old.status == "completed" || old.complete {
        StateType::Completed
    } else if old.stage == "proposed" {
        // Nothing under an idea can be started, so one with work under way is
        // past that.
        let under_way: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM issue i JOIN \"column\" c ON c.id = i.column_id
                 WHERE i.initiative_id = ?1 AND i.archived = 0 AND c.state_type = 'started')",
            [old.id],
            |r| r.get(0),
        )?;
        if !under_way {
            return crate::plans::idea_column(tx, now, &owner(tx)?, &old.project);
        }
        StateType::Backlog
    } else if old.status == "active" {
        StateType::Started
    } else {
        StateType::Backlog
    };
    let columns = projects::list_columns(tx, &old.project)?;
    [wanted, StateType::Backlog, StateType::Unstarted]
        .iter()
        .find_map(|state| columns.iter().find(|c| c.state_type == *state))
        .or_else(|| columns.first())
        .map(|c| c.id)
        .ok_or_else(|| projects::invalid(format!("project {} has no column", old.project)))
}

fn issue_type(tx: &Transaction<'_>, now: i64, old: &Initiative) -> Result<i64, StoreError> {
    let first = tx
        .query_row(
            "SELECT id FROM issue_type WHERE project_id = ?1 ORDER BY id LIMIT 1",
            [old.project_id],
            |r| r.get(0),
        )
        .optional()?;
    match first {
        Some(id) => Ok(id),
        None => Ok(projects::create_issue_type(tx, now, &owner(tx)?, &old.project, "Task")?.id),
    }
}

/// The initiative's text with what a card has no field for. A text too long
/// for a card is cut; the initiative keeps the whole of it.
fn description(tx: &Transaction<'_>, old: &Initiative) -> Result<String, StoreError> {
    let mut text = old.description.clone();
    let requirements = tx
        .prepare(
            "SELECT text, kind, status FROM initiative_requirement
             WHERE initiative_id = ?1 ORDER BY position, id",
        )?
        .query_map([old.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut extra = String::new();
    if !requirements.is_empty() {
        extra.push_str("## Requirements\n\n");
        for (line, kind, status) in requirements {
            let mark = if status == "open" { ' ' } else { 'x' };
            // Writing to a String cannot fail.
            let _ = writeln!(extra, "- [{mark}] {line} ({kind}, {status})");
        }
    }
    if let Some(date) = &old.target_date {
        let _ = writeln!(extra, "\nTarget date: {date}");
    }
    if old.status == "paused" {
        extra.push_str("\nThis was paused.\n");
    }
    if !extra.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(extra.trim());
    }
    Ok(text.chars().take(MAX_DESCRIPTION_CHARS).collect())
}

fn create(tx: &Transaction<'_>, now: i64, old: &Initiative) -> Result<i64, StoreError> {
    let column_id = column(tx, now, old)?;
    let type_id = issue_type(tx, now, old)?;
    let number: i64 = tx.query_row(
        "SELECT next_issue_number FROM project WHERE id = ?1",
        [old.project_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE project SET next_issue_number = ?1 WHERE id = ?2",
        [number + 1, old.project_id],
    )?;
    tx.execute(
        "INSERT INTO issue (project_id, number, type_id, column_id, title, description,
                            position, created, updated)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, COALESCE(MAX(position), 0) + 1024, ?7, ?8
         FROM issue WHERE column_id = ?4",
        params![
            old.project_id,
            number,
            type_id,
            column_id,
            old.name,
            description(tx, old)?,
            old.created,
            old.updated
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO initiative_card (initiative_id, issue_id) VALUES (?1, ?2)",
        [old.id, id],
    )?;
    emit(
        tx,
        now,
        old.project_id,
        ("issue", id),
        "issue.created",
        &json!({
            "number": number,
            "identifier": format!("{}-{number}", old.project),
            "title": old.name,
            "type_id": type_id,
            "column_id": column_id,
            "parent": null,
            "assignee_id": null,
            "context_id": null,
            "initiative": null,
            "priority": null,
            "labels": [],
        }),
    )?;
    Ok(id)
}

fn emit(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    entity: (&str, i64),
    kind: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        entity.0,
        entity.1,
        kind,
        payload,
    )
}

/// Makes `child` a subtask of `parent` unless it has a parent already, or the
/// tree would turn into a circle or grow too deep. Returns whether it did.
fn set_parent(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    child: i64,
    parent: i64,
) -> Result<bool, StoreError> {
    let refused: bool = tx.query_row(
        "WITH RECURSIVE up (id) AS (
             SELECT ?2 UNION SELECT i.parent_id FROM issue i JOIN up ON i.id = up.id
             WHERE i.parent_id IS NOT NULL)
         SELECT EXISTS (SELECT 1 FROM up WHERE id = ?1)
             OR (SELECT parent_id IS NOT NULL FROM issue WHERE id = ?1)",
        [child, parent],
        |r| r.get(0),
    )?;
    if refused || issues::level_of(tx, parent)? + issues::height_of(tx, child)? > MAX_DEPTH {
        return Ok(false);
    }
    tx.execute(
        "UPDATE issue SET parent_id = ?1 WHERE id = ?2",
        [parent, child],
    )?;
    let number: i64 = tx.query_row("SELECT number FROM issue WHERE id = ?1", [parent], |r| {
        r.get(0)
    })?;
    emit(
        tx,
        now,
        project_id,
        ("issue", child),
        "issue.updated",
        &json!({ "changes": { "parent": { "from": null, "to": number } } }),
    )?;
    Ok(true)
}

/// Puts the initiative's issues under its card. One that already belongs to a
/// tree outside the initiative, or does not fit, is linked to the card instead.
fn adopt(tx: &Transaction<'_>, now: i64, old: &Initiative, card: i64) -> Result<(), StoreError> {
    let members = tx
        .prepare(
            "SELECT i.id, p.id IS NOT NULL, p.initiative_id IS ?1
             FROM issue i LEFT JOIN issue p ON p.id = i.parent_id
             WHERE i.initiative_id = ?1 ORDER BY i.number",
        )?
        .query_map([old.id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (member, has_parent, parent_is_member) in members {
        // It comes along under its parent.
        if has_parent && parent_is_member {
            continue;
        }
        if !set_parent(tx, now, old.project_id, member, card)? {
            link(tx, now, old.project_id, "relates", card, member)?;
        }
    }
    Ok(())
}

fn documents(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    card: i64,
) -> Result<(), StoreError> {
    let links = tx
        .prepare(
            "SELECT document_id, created, created_by FROM document_link
             WHERE initiative_id = ?1 ORDER BY id",
        )?
        .query_map([old.id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let number: i64 = tx.query_row("SELECT number FROM issue WHERE id = ?1", [card], |r| {
        r.get(0)
    })?;
    for (document, created, created_by) in links {
        tx.execute(
            "INSERT INTO document_link (document_id, issue_id, created, created_by)
             VALUES (?1, ?2, ?3, ?4)",
            params![document, card, created, created_by],
        )?;
        let link_id = tx.last_insert_rowid();
        emit(
            tx,
            now,
            old.project_id,
            ("document", document),
            "document.link_added",
            &json!({ "link_id": link_id, "target": { "kind": "issue", "number": number } }),
        )?;
    }
    Ok(())
}

/// Adds a link between two cards, if it is not there. `blocks` goes from the
/// blocker; `relates` is stored once, lower id first.
fn link(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    kind: &str,
    mut from: i64,
    mut to: i64,
) -> Result<(), StoreError> {
    if kind == "relates" && from > to {
        std::mem::swap(&mut from, &mut to);
    }
    let added = tx.execute(
        "INSERT OR IGNORE INTO issue_link (from_issue_id, to_issue_id, kind, created)
         VALUES (?1, ?2, ?3, ?4)",
        params![from, to, kind, now],
    )?;
    if added == 0 {
        return Ok(());
    }
    let link_id = tx.last_insert_rowid();
    let end = |id: i64| {
        tx.query_row(
            "SELECT i.number, p.key FROM issue i JOIN project p ON p.id = i.project_id
             WHERE i.id = ?1",
            [id],
            |r| {
                let (number, key): (i64, String) = (r.get(0)?, r.get(1)?);
                Ok(json!({ "number": number, "identifier": format!("{key}-{number}") }))
            },
        )
    };
    emit(
        tx,
        now,
        project_id,
        ("issue", from),
        "link.added",
        &json!({ "link_id": link_id, "kind": kind, "from": end(from)?, "to": end(to)? }),
    )
}

/// `depends_on` becomes "waits for" and `part_of` a subtask; where that cannot
/// be done, and for the other kinds, the cards are related. Links to a card
/// made by an earlier run are included.
fn links(tx: &Transaction<'_>, now: i64, made: &[i64]) -> Result<(), StoreError> {
    let old = tx
        .prepare(
            "SELECT l.kind, l.from_initiative, l.to_initiative, f.issue_id, t.issue_id,
                    n.project_id
             FROM initiative_link l
             JOIN initiative_card f ON f.initiative_id = l.from_initiative
             JOIN initiative_card t ON t.initiative_id = l.to_initiative
             JOIN initiative n ON n.id = l.from_initiative
             ORDER BY l.id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                [r.get::<_, i64>(1)?, r.get::<_, i64>(2)?],
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (kind, ends, from, to, project_id) in old {
        if !ends.iter().any(|end| made.contains(end)) {
            continue;
        }
        match kind.as_str() {
            "part_of" if set_parent(tx, now, project_id, from, to)? => {}
            "depends_on" if !blocks(tx, from, to)? => {
                link(tx, now, project_id, "blocks", to, from)?;
            }
            _ => link(tx, now, project_id, "relates", from, to)?,
        }
    }
    Ok(())
}

/// Whether `from` already holds `to` up, directly or through other cards.
fn blocks(tx: &Transaction<'_>, from: i64, to: i64) -> Result<bool, StoreError> {
    Ok(tx.query_row(
        "WITH RECURSIVE after (id) AS (
             SELECT ?1 UNION SELECT l.to_issue_id FROM issue_link l
             JOIN after ON after.id = l.from_issue_id WHERE l.kind = 'blocks')
         SELECT EXISTS (SELECT 1 FROM after WHERE id = ?2)",
        [from, to],
        |r| r.get(0),
    )?)
}
