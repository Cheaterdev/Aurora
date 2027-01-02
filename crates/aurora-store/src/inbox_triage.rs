//! What people decide about inbox items themselves: who an item is given to,
//! until which day it is put aside, and the history of what was done from the
//! inbox. These are the inbox's only stored data; the items stay derived (see
//! [`crate::inbox`]).
//!
//! A choice belongs to the item it was made for. An item waits since its
//! oldest signal, and a choice applies only while the item has been waiting
//! since before the choice was made. When the item is resolved and the same
//! card or idea later needs a person again, the new item starts unassigned and
//! not put aside, without anything having to clear the old row.
//!
//! Every write is one transaction with its event (`inbox.assigned`,
//! `inbox.deferred`) and its history entry. A choice that changes nothing
//! writes nothing, so repeating one is harmless even without a request id.
//! The actions taken from the inbox (confirm, answer and the rest) write their
//! own events through the functions the other pages use; [`record`] adds their
//! history entry in the same transaction.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::{self, Principal, Role};
use crate::inbox::{self, Item, Kind, Ranked, SubjectKind};
use crate::initiatives::target_end_millis;
use crate::projects::{Rejection, conflict, emit, get_project, invalid};

const DAY_MILLIS: i64 = 86_400_000;

/// How many history entries [`history`] returns at most.
pub const MAX_HISTORY: i64 = 200;

/// The longest detail a history entry keeps, in characters.
const MAX_DETAIL_CHARS: usize = 300;

/// A person an item is given to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Person {
    pub id: i64,
    pub name: String,
}

/// An item with what people decided about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Triaged {
    #[serde(flatten)]
    pub ranked: Ranked,
    pub assignee: Option<Person>,
    /// Put aside until this instant (the start of a day, UTC), in
    /// milliseconds; `None` when it waits now.
    pub deferred_until: Option<i64>,
}

/// One thing done from the inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub id: i64,
    pub time: i64,
    pub actor: String,
    pub project: String,
    pub subject: SubjectKind,
    pub number: i64,
    /// `KEY-n` for a card, `KEY idea n` for an idea.
    pub label: String,
    pub link: String,
    /// The item's kind when it was done.
    pub kind: Kind,
    /// What was done: `assigned`, `unassigned`, `deferred`, `undeferred`, or
    /// the action taken (`confirmed`, `answered`, ...).
    pub action: String,
    pub detail: String,
}

pub(crate) fn person_only(actor: &Principal, what: &str) -> Result<(), StoreError> {
    if actor.role == Role::Agent {
        return Err(Rejection::Forbidden(format!("only a person can {what}")).into());
    }
    Ok(())
}

fn label_of(project: &str, subject: SubjectKind, number: i64) -> (String, String) {
    match subject {
        SubjectKind::Card => (
            format!("{project}-{number}"),
            format!("/p/{project}/{number}"),
        ),
        SubjectKind::Idea => (
            format!("{project} idea {number}"),
            format!("/p/{project}/ideas/{number}"),
        ),
    }
}

/// The item about this card or idea if one waits now, as `viewer` sees it.
pub fn open_item(
    conn: &Connection,
    now: i64,
    viewer: Option<i64>,
    project_key: &str,
    subject: SubjectKind,
    number: i64,
) -> Result<Option<Item>, StoreError> {
    let keys = [project_key.to_string()];
    Ok(inbox::items(conn, now, Some(&keys), viewer)?
        .into_iter()
        .find(|item| item.subject == subject && item.number == number))
}

/// [`open_item`] as `actor` sees it, or a conflict saying the item is gone.
fn waiting_item(
    conn: &Connection,
    now: i64,
    actor: &Principal,
    project_key: &str,
    subject: SubjectKind,
    number: i64,
) -> Result<Item, StoreError> {
    open_item(conn, now, Some(actor.user_id), project_key, subject, number)?.ok_or_else(|| {
        let (label, _) = label_of(project_key, subject, number);
        conflict(format!("nothing about {label} waits for a person any more"))
    })
}

/// The stored choice, as it applies to `item` at `now`.
struct Choice {
    assignee: Option<Person>,
    deferred_until: Option<i64>,
}

fn choice(conn: &Connection, now: i64, item: &Item) -> Result<Choice, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT t.assignee_id, u.name, t.assigned, t.deferred_until, t.deferred
         FROM inbox_triage t
         JOIN project p ON p.id = t.project_id
         LEFT JOIN user u ON u.id = t.assignee_id
         WHERE p.key = ?1 AND t.subject = ?2 AND t.number = ?3",
    )?;
    type Stored = (
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    );
    let stored: Option<Stored> = stmt
        .query_row(
            params![item.project, item.subject.as_str(), item.number],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((assignee_id, name, assigned, until, deferred)) = stored else {
        return Ok(Choice {
            assignee: None,
            deferred_until: None,
        });
    };
    // Made while this item was already waiting; else it was for an earlier one.
    let current = |made: Option<i64>| made.is_some_and(|made| made >= item.since);
    let assignee = match (assignee_id, name) {
        (Some(id), Some(name)) if current(assigned) => Some(Person { id, name }),
        _ => None,
    };
    let deferred_until = until.filter(|until| *until > now && current(deferred));
    Ok(Choice {
        assignee,
        deferred_until,
    })
}

/// [`inbox::ranked`] with each item's assignee and deferral.
pub fn triaged(
    conn: &Connection,
    now: i64,
    allowed: Option<&[String]>,
    viewer: Option<i64>,
) -> Result<Vec<Triaged>, StoreError> {
    inbox::ranked(conn, now, allowed, viewer)?
        .into_iter()
        .map(|ranked| {
            let Choice {
                assignee,
                deferred_until,
            } = choice(conn, now, &ranked.item)?;
            Ok(Triaged {
                ranked,
                assignee,
                deferred_until,
            })
        })
        .collect()
}

fn clip(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((cut, _)) => format!("{}\u{2026}", &text[..cut]),
        None => text.to_string(),
    }
}

/// Adds a history entry for something done about `item`.
fn write_entry(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    item: &Item,
    action: &str,
    detail: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO inbox_history (time, actor_id, project_id, subject, number, kind, action, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            now,
            actor.user_id,
            project_id,
            item.subject.as_str(),
            item.number,
            item.kind.as_str(),
            action,
            clip(detail),
        ],
    )?;
    Ok(())
}

/// Records, in the caller's transaction, that `action` was taken from the
/// inbox on the item about this card or idea. Call it before the action
/// itself, which may resolve the item: it reads the item to know its kind and
/// refuses with a conflict when nothing waits any more.
#[allow(clippy::too_many_arguments)]
pub fn record(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    subject: SubjectKind,
    number: i64,
    action: &str,
    detail: &str,
) -> Result<Item, StoreError> {
    let project = get_project(tx, project_key)?;
    let item = waiting_item(tx, now, actor, project_key, subject, number)?;
    write_entry(tx, now, actor, project.id, &item, action, detail)?;
    Ok(item)
}

/// Saves the choice and returns the row's id.
fn upsert(
    tx: &Transaction<'_>,
    project_id: i64,
    item: &Item,
    set: &str,
    values: (Option<i64>, i64),
) -> Result<i64, StoreError> {
    // `set` is one of two fixed column pairs, never input.
    let (first, second) = match set {
        "assign" => ("assignee_id", "assigned"),
        _ => ("deferred_until", "deferred"),
    };
    tx.execute(
        &format!(
            "INSERT INTO inbox_triage (project_id, subject, number, {first}, {second})
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (project_id, subject, number)
             DO UPDATE SET {first} = excluded.{first}, {second} = excluded.{second}"
        ),
        params![
            project_id,
            item.subject.as_str(),
            item.number,
            values.0,
            values.1
        ],
    )?;
    Ok(tx.query_row(
        "SELECT id FROM inbox_triage WHERE project_id = ?1 AND subject = ?2 AND number = ?3",
        params![project_id, item.subject.as_str(), item.number],
        |r| r.get(0),
    )?)
}

/// Gives the item about this card or idea to a person or a human team, or to
/// nobody (`None`). Returns whether anything changed.
pub fn assign(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    subject: SubjectKind,
    number: i64,
    assignee: Option<i64>,
) -> Result<bool, StoreError> {
    person_only(actor, "assign an inbox item")?;
    let project = get_project(tx, project_key)?;
    let item = waiting_item(tx, now, actor, project_key, subject, number)?;
    let to = match assignee {
        Some(id) => {
            let user = auth::get_user(tx, id)?;
            if user.disabled || (user.kind != "human" && !crate::teams::is_human_team(tx, id)?) {
                return Err(invalid(
                    "an inbox item can be given only to people: an enabled account or human team",
                ));
            }
            Some(user)
        }
        None => None,
    };
    let before = choice(tx, now, &item)?;
    if before.assignee.as_ref().map(|p| p.id) == assignee {
        return Ok(false);
    }
    let row = upsert(tx, project.id, &item, "assign", (assignee, now))?;
    let (action, detail) = match (&to, &before.assignee) {
        (Some(user), _) => ("assigned", user.name.clone()),
        (None, Some(was)) => ("unassigned", was.name.clone()),
        (None, None) => ("unassigned", String::new()),
    };
    write_entry(tx, now, actor, project.id, &item, action, &detail)?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "inbox_item",
        row,
        "inbox.assigned",
        &json!({
            "subject": item.subject,
            "number": item.number,
            "label": item.label,
            "kind": item.kind,
            "assignee_id": assignee,
        }),
    )?;
    Ok(true)
}

/// Puts the item about this card or idea aside until the start of `day`
/// (`YYYY-MM-DD`, UTC), or brings it back now (`None`). The day must be after
/// today. Returns whether anything changed.
pub fn defer(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    subject: SubjectKind,
    number: i64,
    day: Option<&str>,
) -> Result<bool, StoreError> {
    person_only(actor, "defer an inbox item")?;
    let until = match day.map(str::trim) {
        Some(text) => {
            let end = target_end_millis(text).ok_or_else(|| {
                invalid("the day must be a date written YYYY-MM-DD, such as 2026-12-31")
            })?;
            let start = end - DAY_MILLIS;
            if start <= now {
                return Err(invalid("an item can be put aside only until a later day"));
            }
            Some(start)
        }
        None => None,
    };
    let project = get_project(tx, project_key)?;
    let item = waiting_item(tx, now, actor, project_key, subject, number)?;
    let before = choice(tx, now, &item)?;
    if before.deferred_until == until {
        return Ok(false);
    }
    let row = upsert(tx, project.id, &item, "defer", (until, now))?;
    let (action, detail) = match day {
        Some(text) => ("deferred", text.trim().to_string()),
        None => ("undeferred", String::new()),
    };
    write_entry(tx, now, actor, project.id, &item, action, &detail)?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "inbox_item",
        row,
        "inbox.deferred",
        &json!({
            "subject": item.subject,
            "number": item.number,
            "label": item.label,
            "kind": item.kind,
            "until": until,
        }),
    )?;
    Ok(true)
}

/// Takes a run that ended badly out of the inbox. A repeat changes nothing.
pub fn dismiss_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    run_id: i64,
) -> Result<(), StoreError> {
    person_only(actor, "dismiss a run")?;
    let project = get_project(tx, project_key)?;
    let changed = tx.execute(
        "UPDATE run SET dismissed = ?1
         WHERE id = ?2 AND dismissed IS NULL
           AND issue_id = (SELECT id FROM issue WHERE project_id = ?3 AND number = ?4)",
        params![now, run_id, project.id, number],
    )?;
    if changed > 0 {
        emit(
            tx,
            now,
            actor,
            project.id,
            "run",
            run_id,
            "run.dismissed",
            &json!({ "number": number }),
        )?;
    }
    Ok(())
}

/// The newest `limit` history entries (at most [`MAX_HISTORY`]), newest first.
pub fn history(conn: &Connection, limit: i64) -> Result<Vec<Entry>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT h.id, h.time, u.name, p.key, h.subject, h.number, h.kind, h.action, h.detail
         FROM inbox_history h
         JOIN user u ON u.id = h.actor_id
         JOIN project p ON p.id = h.project_id
         ORDER BY h.time DESC, h.id DESC
         LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit.clamp(0, MAX_HISTORY)], |r| {
        let subject_text: String = r.get(4)?;
        let kind_text: String = r.get(6)?;
        let subject = SubjectKind::parse(&subject_text).ok_or_else(|| {
            rusqlite::Error::InvalidColumnType(4, subject_text, rusqlite::types::Type::Text)
        })?;
        let kind = Kind::parse(&kind_text).ok_or_else(|| {
            rusqlite::Error::InvalidColumnType(6, kind_text, rusqlite::types::Type::Text)
        })?;
        let project: String = r.get(3)?;
        let number: i64 = r.get(5)?;
        let (label, link) = label_of(&project, subject, number);
        Ok(Entry {
            id: r.get(0)?,
            time: r.get(1)?,
            actor: r.get(2)?,
            project,
            subject,
            number,
            label,
            link,
            kind,
            action: r.get(7)?,
            detail: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
