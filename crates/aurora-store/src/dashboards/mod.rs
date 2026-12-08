//! Declarative dashboards: a dashboard is a JSON definition (a title and a list
//! of widgets) kept in the database and evaluated when it is opened. People
//! and extensions both save definitions; neither can run anything but the
//! fixed vocabulary of [`definition`].
//!
//! The built-in dashboard of live runs is code (`crate::dashboard`, singular)
//! and is not one of these.
//!
//! # Who may do what
//!
//! Owners and members create, replace and delete dashboards. An extension
//! with the `dashboards.manage` permission does the same, but only to
//! dashboards it shipped itself; deleting the extension deletes them, one event
//! each, in the same transaction. A dashboard made by a person is never
//! changed by an extension, and the other way round an owner may change any.
//! Any signed-in user may read a dashboard's data; the widgets only see the
//! projects the reader's key may see. Other agents cannot change anything.
//!
//! # A bad definition
//!
//! A definition is checked when it is saved (a refused save names every
//! problem and where it is) and again each time it is evaluated, because what
//! is valid can change with a release or when a project goes away. A
//! definition that no longer parses, or a widget that cannot be evaluated,
//! shows its error in place of its content; the rest of the page still shows.
//!
//! Every change and its event are written in one transaction.

pub mod definition;
pub mod eval;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::extensions;
use crate::projects::{Rejection, conflict, emit_as, invalid, not_found};

pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_TITLE_CHARS: usize = 80;
/// The largest definition, as JSON text.
pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
/// How many dashboards there may be, so the list stays a page.
pub const MAX_DASHBOARDS: i64 = 200;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Dashboard {
    pub id: i64,
    pub name: String,
    pub title: String,
    pub description: String,
    pub widgets: usize,
    /// The extension that shipped it; `None` for one a person made.
    pub extension: Option<String>,
    pub created: i64,
    pub updated: i64,
    /// The definition as it was saved.
    pub definition: Value,
}

/// A dashboard in a list: everything but the definition.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub id: i64,
    pub name: String,
    pub title: String,
    pub description: String,
    pub widgets: usize,
    pub extension: Option<String>,
    pub updated: i64,
    /// Each widget's type and width, in order, for a picture of the layout.
    /// Not part of the API: the definition says it.
    #[serde(skip)]
    pub shapes: Vec<Shape>,
}

/// A widget's type (`count`, `chart`, `table`) and width (`third`, `half`,
/// `full`), the width defaulted as the page lays it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    pub kind: &'static str,
    pub width: &'static str,
}

fn shapes(definition: &Value) -> Vec<Shape> {
    let widgets = definition.get("widgets").and_then(Value::as_array);
    widgets
        .map(|all| {
            all.iter()
                .map(|w| {
                    let kind = match w.get("type").and_then(Value::as_str) {
                        Some("chart") => "chart",
                        Some("table") => "table",
                        _ => "count",
                    };
                    let width = match (w.get("width").and_then(Value::as_str), kind) {
                        (Some("third"), _) | (None, "count") => "third",
                        (Some("half"), _) | (None, "chart") => "half",
                        _ => "full",
                    };
                    Shape { kind, width }
                })
                .collect()
        })
        .unwrap_or_default()
}

impl Dashboard {
    fn summary(&self) -> Summary {
        Summary {
            id: self.id,
            name: self.name.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            widgets: self.widgets,
            extension: self.extension.clone(),
            updated: self.updated,
            shapes: shapes(&self.definition),
        }
    }
}

/// A dashboard evaluated: its widgets with their data, or the reason it could
/// not be read. `widgets` is empty exactly when `error` is set.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DashboardData {
    pub name: String,
    pub title: String,
    pub description: String,
    pub extension: Option<String>,
    /// The time the numbers are of, milliseconds.
    pub now: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub widgets: Vec<eval::WidgetResult>,
}

/// What a dry run found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Validation {
    pub valid: bool,
    pub errors: Vec<String>,
}

const SELECT: &str = "SELECT d.id, d.name, d.title, d.definition_json, e.name, d.created, d.updated
                      FROM dashboard d LEFT JOIN extension e ON e.id = d.extension_id";

fn row(row: &Row<'_>) -> rusqlite::Result<Dashboard> {
    let text: String = row.get(3)?;
    // A stored definition always held valid JSON (a CHECK says so).
    let definition: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(Dashboard {
        id: row.get(0)?,
        name: row.get(1)?,
        title: row.get(2)?,
        description: definition
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        widgets: definition
            .get("widgets")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        definition,
        extension: row.get(4)?,
        created: row.get(5)?,
        updated: row.get(6)?,
    })
}

pub fn get(conn: &Connection, name: &str) -> Result<Dashboard, StoreError> {
    conn.query_row(&format!("{SELECT} WHERE d.name = ?1"), [name], self::row)
        .optional()?
        .ok_or_else(|| not_found("dashboard"))
}

pub fn list(conn: &Connection) -> Result<Vec<Summary>, StoreError> {
    let mut stmt = conn.prepare(&format!("{SELECT} ORDER BY d.title COLLATE NOCASE, d.id"))?;
    let rows = stmt.query_map([], self::row)?;
    let mut all = Vec::new();
    for found in rows {
        all.push(found?.summary());
    }
    Ok(all)
}

/// Checks a definition as a person or an extension submits it.
pub fn check(value: &Value) -> Result<definition::Definition, StoreError> {
    if value.to_string().len() > MAX_DEFINITION_BYTES {
        return Err(invalid(format!(
            "the definition is larger than {} KiB",
            MAX_DEFINITION_BYTES / 1024
        )));
    }
    definition::parse(value).map_err(|problems| {
        invalid(format!(
            "the definition has problems: {}",
            problems.join("; ")
        ))
    })
}

/// The dry run: whether a definition would be accepted, and every problem if not.
pub fn validate(value: &Value) -> Validation {
    if value.to_string().len() > MAX_DEFINITION_BYTES {
        return Validation {
            valid: false,
            errors: vec![format!(
                "definition: larger than {} KiB",
                MAX_DEFINITION_BYTES / 1024
            )],
        };
    }
    match definition::parse(value) {
        Ok(_) => Validation {
            valid: true,
            errors: Vec::new(),
        },
        Err(errors) => Validation {
            valid: false,
            errors,
        },
    }
}

/// Who is changing a dashboard: people always, an extension (its permission is
/// checked where the request enters), no other agent.
fn actor_extension(conn: &Connection, actor: &Principal) -> Result<Option<i64>, StoreError> {
    if actor.role != Role::Agent {
        return Ok(None);
    }
    match extensions::extension_of_user(conn, actor.user_id)? {
        Some(ext) => Ok(Some(ext.id)),
        None => Err(Rejection::Forbidden("agents cannot manage dashboards".into()).into()),
    }
}

fn payload(dashboard: &Dashboard) -> Value {
    json!({
        "name": dashboard.name,
        "title": dashboard.title,
        "widgets": dashboard.widgets,
        "extension": dashboard.extension,
    })
}

pub fn create(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    value: &Value,
) -> Result<Dashboard, StoreError> {
    let extension = actor_extension(tx, actor)?;
    let parsed = check(value)?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM dashboard WHERE name = ?1)",
        [&parsed.name],
        |r| r.get(0),
    )?;
    if taken {
        return Err(conflict(format!(
            "a dashboard named {} already exists",
            parsed.name
        )));
    }
    let count: i64 = tx.query_row("SELECT COUNT(*) FROM dashboard", [], |r| r.get(0))?;
    if count >= MAX_DASHBOARDS {
        return Err(conflict(format!(
            "there are already {MAX_DASHBOARDS} dashboards; delete one first"
        )));
    }
    tx.execute(
        "INSERT INTO dashboard (name, title, definition_json, extension_id, created_by, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![
            parsed.name,
            parsed.title,
            value.to_string(),
            extension,
            actor.user_id,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    let dashboard = get(tx, &parsed.name)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "dashboard",
        id,
        "dashboard.created",
        &payload(&dashboard),
    )?;
    Ok(dashboard)
}

/// An extension changes only what it shipped.
fn may_change(conn: &Connection, actor: &Principal, current: &Dashboard) -> Result<(), StoreError> {
    let Some(mine) = actor_extension(conn, actor)? else {
        return Ok(());
    };
    let owner: Option<i64> = conn.query_row(
        "SELECT extension_id FROM dashboard WHERE id = ?1",
        [current.id],
        |r| r.get(0),
    )?;
    if owner == Some(mine) {
        return Ok(());
    }
    Err(Rejection::Forbidden(
        "this dashboard was not shipped by this extension, so it cannot change it".into(),
    )
    .into())
}

/// Replaces the definition of `name`. The name inside the definition must be
/// the same: a dashboard is renamed by saving a new one and deleting the old.
/// Saving what is already saved changes nothing and writes no event.
pub fn replace(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    name: &str,
    value: &Value,
) -> Result<Dashboard, StoreError> {
    actor_extension(tx, actor)?;
    let current = get(tx, name)?;
    may_change(tx, actor, &current)?;
    let parsed = check(value)?;
    if parsed.name != current.name {
        return Err(invalid(
            "the name in the definition must be the dashboard's own name; \
             to rename, save a new dashboard and delete this one",
        ));
    }
    if current.definition == *value {
        return Ok(current);
    }
    tx.execute(
        "UPDATE dashboard SET title = ?1, definition_json = ?2, updated = ?3 WHERE id = ?4",
        params![parsed.title, value.to_string(), now, current.id],
    )?;
    let dashboard = get(tx, name)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "dashboard",
        current.id,
        "dashboard.updated",
        &payload(&dashboard),
    )?;
    Ok(dashboard)
}

pub fn delete(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    name: &str,
) -> Result<(), StoreError> {
    actor_extension(tx, actor)?;
    let current = get(tx, name)?;
    may_change(tx, actor, &current)?;
    remove(tx, now, actor.user_id, &current)
}

fn remove(
    tx: &Transaction<'_>,
    now: i64,
    actor_id: i64,
    current: &Dashboard,
) -> Result<(), StoreError> {
    tx.execute("DELETE FROM dashboard WHERE id = ?1", [current.id])?;
    emit_as(
        tx,
        now,
        Some(actor_id),
        None,
        "dashboard",
        current.id,
        "dashboard.deleted",
        &json!({ "name": current.name }),
    )?;
    Ok(())
}

/// Deletes the dashboards an extension shipped; the extension's own deletion
/// calls it before the extension row goes.
pub(crate) fn delete_of_extension(
    tx: &Transaction<'_>,
    now: i64,
    actor_id: i64,
    extension_id: i64,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare(&format!("{SELECT} WHERE d.extension_id = ?1 ORDER BY d.id"))?;
    let shipped: Vec<Dashboard> = stmt
        .query_map([extension_id], self::row)?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    for dashboard in &shipped {
        remove(tx, now, actor_id, dashboard)?;
    }
    Ok(())
}

/// Evaluates dashboard `name` as of `now`. `allowed` limits what the widgets
/// see to those projects (`None`: all).
///
/// A stored definition that no longer parses is not an error of the call: the
/// answer carries it as `error`, so a page can say what is wrong.
pub fn data(
    conn: &Connection,
    name: &str,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<DashboardData, StoreError> {
    let stored = get(conn, name)?;
    let mut data = DashboardData {
        name: stored.name.clone(),
        title: stored.title.clone(),
        description: stored.description.clone(),
        extension: stored.extension.clone(),
        now,
        error: None,
        widgets: Vec::new(),
    };
    match definition::parse(&stored.definition) {
        Ok(parsed) => data.widgets = eval::evaluate(conn, &parsed, now, allowed)?,
        Err(problems) => {
            data.error = Some(format!(
                "this dashboard's definition is not valid: {}",
                problems.join("; ")
            ));
        }
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shape_takes_the_width_the_page_gives_its_type() {
        let definition = serde_json::json!({ "widgets": [
            { "type": "count" },
            { "type": "chart" },
            { "type": "table" },
            { "type": "table", "width": "half" },
        ]});
        let found: Vec<_> = shapes(&definition)
            .iter()
            .map(|s| (s.kind, s.width))
            .collect();
        assert_eq!(
            found,
            [
                ("count", "third"),
                ("chart", "half"),
                ("table", "full"),
                ("table", "half")
            ]
        );
    }
}
