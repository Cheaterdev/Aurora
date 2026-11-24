//! Automations: simple rules that react to events (when, if, then) without an
//! extension.
//!
//! A rule belongs to a project and has a **trigger** (an event kind), a
//! **condition** (a small declarative structure) and an ordered list of up to
//! [`MAX_ACTIONS`] **actions**. The server runs one internal consumer, named
//! [`CONSUMER`], over the event log. For each event it finds the enabled rules
//! of the event's project that trigger on its kind, evaluates their conditions
//! against the event and the current state of its issue, and applies the
//! actions as the automation user (role `agent`), so the completion policy and
//! confirmation apply exactly as for an agent.
//!
//! # Exactly once
//!
//! Delivery is at-least-once, so a firing is idempotent: the firing log row
//! (`UNIQUE (rule_id, event_id)`), the effect of the actions, the events they
//! write, and the consumer's cursor move are one transaction ([`step`]).
//! Handling an event twice fires a rule once.
//!
//! # Loops
//!
//! Events written while a firing applies its actions are recorded in
//! `automation_origin` with the rule chain that caused them and their depth.
//! A rule never fires on an event whose chain already contains it, and no
//! chain is longer than [`Limits::max_depth`]; a rule that fires more than
//! [`Limits::per_minute`] times a minute is refused (and a warning event is
//! written at most once a minute). A refusal is logged like a firing. A rule
//! that is certain to retrigger itself (it has no condition and an action
//! writes the kind it triggers on) is rejected when it is saved.
//!
//! # Condition grammar
//!
//! ```text
//! condition := {}                                  (always true)
//!            | { "all": [condition, ...] }         (at most 10 entries)
//!            | { "any": [condition, ...] }
//!            | { "not": condition }
//!            | { "field": F, "op": OP, "value": V }
//! OP        := "eq" | "ne" | "in" | "contains"
//! ```
//!
//! At most [`MAX_CONDITION_NODES`] nodes and [`MAX_CONDITION_DEPTH`] levels.
//! `in` takes a list of at most 20 values; `contains` is membership for list
//! fields (`labels`) and a case-insensitive substring test for text. Fields:
//!
//! | field | meaning |
//! |-------|---------|
//! | `column_id`, `state_type` | the issue's column now, and its state type |
//! | `from_column_id`, `to_column_id`, `from_state_type`, `to_state_type` | the move (`issue.moved` only) |
//! | `assignee_id` | user id, `null` when unassigned |
//! | `type_id`, `priority` (`null` when none), `title`, `labels` (list of ids) | the issue now |
//! | `actor_id` | the user who caused the event |
//! | `payload.<name>[.<name>...]` | a field of the event's payload (at most 5 names) |
//!
//! A field that does not exist for this event (`to_column_id` on a comment)
//! makes the comparison false, whatever the operator, so `ne` does not match it.
//!
//! # Actions
//!
//! `{"kind": "move", "column_id": n}`, `{"kind": "assign", "assignee_id": n or
//! null}`, `{"kind": "add_label", "label_id": n}`, `{"kind": "remove_label",
//! "label_id": n}` and `{"kind": "comment", "text": "..."}`. The comment text
//! may use `{issue}`, `{title}`, `{actor}` and `{rule}`; it is plain text, never
//! code. Actions only touch the rule's own project and the issue of the event.
//! If one action is refused or fails, none of the rule's actions stays applied
//! and the firing is logged as `refused` or `failed`.
//!
//! Turning a rule on (or creating it) starts it from the current position of
//! the log: events written before are never replayed to it.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{self, Principal, Role, Scope};
use crate::events::{self, Event, EventFilter, Start};
use crate::issues::{IssuePatch, MoveTarget};
use crate::projects::{Project, Rejection, conflict, emit_as, get_project, invalid, not_found};

/// The name of the internal consumer's cursor.
pub const CONSUMER: &str = "automations";
pub const MAX_ACTIONS: usize = 5;
pub const MAX_CONDITION_NODES: usize = 30;
pub const MAX_CONDITION_DEPTH: usize = 4;
pub const MAX_NAME_CHARS: usize = 80;
pub const MAX_COMMENT_CHARS: usize = 2000;
const MAX_LIST: usize = 20;
const MAX_TEXT: usize = 200;
const MAX_PATH: usize = 5;
const MINUTE_MS: i64 = 60_000;

/// The event kinds a rule may trigger on.
pub const TRIGGERS: &[&str] = &[
    "issue.created",
    "issue.updated",
    "issue.moved",
    "issue.archived",
    "issue.unarchived",
    "comment.created",
    "link.added",
    "link.removed",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The most firings one chain of automation-caused events may be deep.
    pub max_depth: i64,
    /// The most times one rule fires in a minute.
    pub per_minute: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_depth: 5,
            per_minute: 30,
        }
    }
}

// ---- the model ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    pub event: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Move { column_id: i64 },
    Assign { assignee_id: Option<i64> },
    AddLabel { label_id: i64 },
    RemoveLabel { label_id: i64 },
    Comment { text: String },
}

impl Action {
    /// The event kind this action writes.
    fn writes(&self) -> &'static str {
        match self {
            Action::Move { .. } => "issue.moved",
            Action::Assign { .. } | Action::AddLabel { .. } | Action::RemoveLabel { .. } => {
                "issue.updated"
            }
            Action::Comment { .. } => "comment.created",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LastFiring {
    pub time: i64,
    pub outcome: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rule {
    pub id: i64,
    pub project: String,
    pub name: String,
    pub enabled: bool,
    pub trigger: Trigger,
    pub condition: Value,
    pub actions: Vec<Action>,
    pub created_by: i64,
    pub created: i64,
    pub updated: i64,
    pub last_firing: Option<LastFiring>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRule {
    pub name: String,
    pub trigger: Trigger,
    #[serde(default)]
    pub condition: Option<Value>,
    pub actions: Vec<Value>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Only the fields that are present change. `condition: {}` clears the condition.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulePatch {
    pub name: Option<String>,
    pub trigger: Option<Trigger>,
    pub condition: Option<Value>,
    pub actions: Option<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Firing {
    pub id: i64,
    pub rule_id: i64,
    pub rule_name: String,
    pub project: String,
    /// The event that triggered the rule.
    pub event_id: i64,
    pub time: i64,
    /// `fired`, `refused` (a policy or a limit said no) or `failed`.
    pub outcome: String,
    pub reason: String,
    pub actions: Value,
    /// How many firings deep the chain was when this one happened.
    pub depth: i64,
}

// ---- the condition ----

#[derive(Debug, Clone, PartialEq)]
enum Cond {
    All(Vec<Cond>),
    Any(Vec<Cond>),
    Not(Box<Cond>),
    Leaf { field: Field, op: Op, value: Value },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    In,
    Contains,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Field {
    ColumnId,
    StateType,
    FromColumnId,
    ToColumnId,
    FromStateType,
    ToStateType,
    AssigneeId,
    TypeId,
    Priority,
    Title,
    Labels,
    ActorId,
    Payload(Vec<String>),
}

fn parse_field(name: &str) -> Result<Field, String> {
    Ok(match name {
        "column_id" => Field::ColumnId,
        "state_type" => Field::StateType,
        "from_column_id" => Field::FromColumnId,
        "to_column_id" => Field::ToColumnId,
        "from_state_type" => Field::FromStateType,
        "to_state_type" => Field::ToStateType,
        "assignee_id" => Field::AssigneeId,
        "type_id" => Field::TypeId,
        "priority" => Field::Priority,
        "title" => Field::Title,
        "labels" => Field::Labels,
        "actor_id" => Field::ActorId,
        _ => {
            let Some(path) = name.strip_prefix("payload.") else {
                return Err(format!(
                    "unknown field {name:?}; use column_id, state_type, from_column_id, \
                     to_column_id, from_state_type, to_state_type, assignee_id, type_id, \
                     priority, title, labels, actor_id or payload.<name>"
                ));
            };
            let parts: Vec<String> = path.split('.').map(String::from).collect();
            let ok = parts.len() <= MAX_PATH
                && parts.iter().all(|p| {
                    (1..=40).contains(&p.len())
                        && p.chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                });
            if !ok {
                return Err(format!(
                    "bad payload path {name:?}: up to {MAX_PATH} names of letters, digits, '_' or '-'"
                ));
            }
            Field::Payload(parts)
        }
    })
}

fn parse_condition(value: &Value) -> Result<Cond, String> {
    let mut nodes = 0;
    let cond = parse_node(value, 1, &mut nodes)?;
    Ok(cond)
}

fn parse_node(value: &Value, depth: usize, nodes: &mut usize) -> Result<Cond, String> {
    *nodes += 1;
    if *nodes > MAX_CONDITION_NODES {
        return Err(format!(
            "the condition has more than {MAX_CONDITION_NODES} parts"
        ));
    }
    if depth > MAX_CONDITION_DEPTH {
        return Err(format!(
            "the condition is nested deeper than {MAX_CONDITION_DEPTH} levels"
        ));
    }
    let Some(map) = value.as_object() else {
        return Err(format!("a condition is an object, found {value}"));
    };
    if map.is_empty() {
        return Ok(Cond::All(Vec::new()));
    }
    if let Some(list) = map.get("all").or_else(|| map.get("any")) {
        let name = if map.contains_key("all") {
            "all"
        } else {
            "any"
        };
        if map.len() != 1 {
            return Err(format!("{name} must be the only key of its object"));
        }
        let Some(items) = list.as_array() else {
            return Err(format!("{name} takes a list of conditions"));
        };
        if items.len() > 10 {
            return Err(format!("{name} takes at most 10 conditions"));
        }
        let parts = items
            .iter()
            .map(|item| parse_node(item, depth + 1, nodes))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(if name == "all" {
            Cond::All(parts)
        } else {
            Cond::Any(parts)
        });
    }
    if let Some(inner) = map.get("not") {
        if map.len() != 1 {
            return Err("not must be the only key of its object".into());
        }
        return Ok(Cond::Not(Box::new(parse_node(inner, depth + 1, nodes)?)));
    }
    for key in map.keys() {
        if !matches!(key.as_str(), "field" | "op" | "value") {
            return Err(format!(
                "unknown key {key:?} in a condition; use all, any, not, or field, op and value"
            ));
        }
    }
    let field = map
        .get("field")
        .and_then(Value::as_str)
        .ok_or("a comparison needs a text \"field\"")?;
    let field = parse_field(field)?;
    let op = match map.get("op").and_then(Value::as_str) {
        Some("eq") => Op::Eq,
        Some("ne") => Op::Ne,
        Some("in") => Op::In,
        Some("contains") => Op::Contains,
        _ => return Err("\"op\" must be eq, ne, in or contains".into()),
    };
    let value = map.get("value").ok_or("a comparison needs a \"value\"")?;
    let scalar_ok = |v: &Value| match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => s.chars().count() <= MAX_TEXT,
        _ => false,
    };
    match op {
        Op::In => match value.as_array() {
            Some(items) if items.len() <= MAX_LIST && items.iter().all(scalar_ok) => {}
            _ => {
                return Err(format!(
                    "\"in\" takes a list of at most {MAX_LIST} plain values"
                ));
            }
        },
        _ if !scalar_ok(value) => {
            return Err(format!(
                "\"value\" must be a number, text, true, false or null (text up to {MAX_TEXT} characters)"
            ));
        }
        _ => {}
    }
    Ok(Cond::Leaf {
        field,
        op,
        value: value.clone(),
    })
}

/// What a condition is evaluated against.
struct Facts {
    issue: Option<IssueFacts>,
    from_state: Option<String>,
    to_state: Option<String>,
    actor: Option<i64>,
    payload: Value,
}

struct IssueFacts {
    number: i64,
    identifier: String,
    title: String,
    column_id: i64,
    state: String,
    assignee: Option<i64>,
    type_id: i64,
    priority: Option<String>,
    labels: Vec<i64>,
}

impl Facts {
    fn field(&self, field: &Field) -> Option<Value> {
        let issue = self.issue.as_ref();
        match field {
            Field::ColumnId => issue.map(|i| json!(i.column_id)),
            Field::StateType => issue.map(|i| json!(i.state)),
            Field::AssigneeId => issue.map(|i| json!(i.assignee)),
            Field::TypeId => issue.map(|i| json!(i.type_id)),
            Field::Priority => issue.map(|i| json!(i.priority)),
            Field::Title => issue.map(|i| json!(i.title)),
            Field::Labels => issue.map(|i| json!(i.labels)),
            Field::FromColumnId => self.payload["from"]
                .get("column_id")
                .filter(|v| v.is_i64())
                .cloned(),
            Field::ToColumnId => self.payload["to"]
                .get("column_id")
                .filter(|v| v.is_i64())
                .cloned(),
            Field::FromStateType => self.from_state.as_ref().map(|s| json!(s)),
            Field::ToStateType => self.to_state.as_ref().map(|s| json!(s)),
            Field::ActorId => self.actor.map(|a| json!(a)),
            Field::Payload(path) => {
                let mut at = &self.payload;
                for name in path {
                    at = at.get(name)?;
                }
                Some(at.clone())
            }
        }
    }

    fn holds(&self, cond: &Cond) -> bool {
        match cond {
            Cond::All(parts) => parts.iter().all(|c| self.holds(c)),
            Cond::Any(parts) => parts.iter().any(|c| self.holds(c)),
            Cond::Not(inner) => !self.holds(inner),
            Cond::Leaf { field, op, value } => {
                let Some(actual) = self.field(field) else {
                    return false;
                };
                match op {
                    Op::Eq => &actual == value,
                    Op::Ne => &actual != value,
                    Op::In => value.as_array().is_some_and(|list| list.contains(&actual)),
                    Op::Contains => match &actual {
                        Value::Array(items) => items.contains(value),
                        Value::String(text) => value
                            .as_str()
                            .is_some_and(|part| text.to_lowercase().contains(&part.to_lowercase())),
                        _ => false,
                    },
                }
            }
        }
    }
}

fn state_of_column(conn: &Connection, id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT state_type FROM \"column\" WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

fn facts_of(conn: &Connection, event: &Event) -> Result<Facts, StoreError> {
    let issue = if event.entity_kind == "issue" {
        conn.query_row(
            "SELECT i.number, p.key, i.title, i.column_id, c.state_type, i.assignee_id,
                    i.type_id, i.priority
             FROM issue i JOIN project p ON p.id = i.project_id
                          JOIN \"column\" c ON c.id = i.column_id
             WHERE i.id = ?1",
            [event.entity_id],
            |r| {
                let number: i64 = r.get(0)?;
                let key: String = r.get(1)?;
                Ok(IssueFacts {
                    number,
                    identifier: format!("{key}-{number}"),
                    title: r.get(2)?,
                    column_id: r.get(3)?,
                    state: r.get(4)?,
                    assignee: r.get(5)?,
                    type_id: r.get(6)?,
                    priority: r.get(7)?,
                    labels: Vec::new(),
                })
            },
        )
        .optional()?
    } else {
        None
    };
    let issue = match issue {
        Some(mut issue) => {
            let mut stmt = conn.prepare(
                "SELECT label_id FROM issue_label WHERE issue_id = ?1 ORDER BY label_id",
            )?;
            issue.labels = stmt
                .query_map([event.entity_id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Some(issue)
        }
        None => None,
    };
    let column_state = |side: &str| -> Result<Option<String>, StoreError> {
        match event.payload[side]["column_id"].as_i64() {
            Some(id) => state_of_column(conn, id),
            None => Ok(None),
        }
    };
    let (from_state, to_state) = if event.kind == "issue.moved" {
        (column_state("from")?, column_state("to")?)
    } else {
        (None, None)
    };
    Ok(Facts {
        issue,
        from_state,
        to_state,
        actor: event.actor,
        payload: event.payload.clone(),
    })
}

/// Whether `condition` holds for `event` now. Used by the dry run.
pub fn condition_holds(
    conn: &Connection,
    condition: &Value,
    event: &Event,
) -> Result<bool, StoreError> {
    let cond = parse_condition(condition).map_err(invalid)?;
    Ok(facts_of(conn, event)?.holds(&cond))
}

// ---- validation ----

fn clean_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "the rule name must be 1-{MAX_NAME_CHARS} characters without control characters"
        )));
    }
    Ok(name.to_string())
}

fn parse_actions(
    project: &Project,
    conn: &Connection,
    raw: &[Value],
) -> Result<Vec<Action>, StoreError> {
    if raw.is_empty() || raw.len() > MAX_ACTIONS {
        return Err(invalid(format!(
            "a rule has 1 to {MAX_ACTIONS} actions, found {}",
            raw.len()
        )));
    }
    let mut actions = Vec::new();
    for (n, item) in raw.iter().enumerate() {
        let at = n + 1;
        if item.get("kind").and_then(Value::as_str) == Some("assign")
            && item.get("assignee_id").is_none()
        {
            return Err(invalid(format!(
                "action {at}: assign needs assignee_id (a user id, or null to unassign)"
            )));
        }
        let action: Action = serde_json::from_value(item.clone())
            .map_err(|err| invalid(format!("action {at}: {err}")))?;
        let exists = |sql: &str, id: i64| -> Result<bool, StoreError> {
            Ok(conn
                .query_row(sql, params![id, project.id], |_| Ok(()))
                .optional()?
                .is_some())
        };
        match &action {
            Action::Move { column_id } => {
                if !exists(
                    "SELECT 1 FROM \"column\" WHERE id = ?1 AND project_id = ?2",
                    *column_id,
                )? {
                    return Err(invalid(format!(
                        "action {at}: column {column_id} is not a column of project {}",
                        project.key
                    )));
                }
            }
            Action::Assign { assignee_id } => {
                if let Some(id) = assignee_id
                    && conn
                        .query_row("SELECT 1 FROM user WHERE id = ?1", [id], |_| Ok(()))
                        .optional()?
                        .is_none()
                {
                    return Err(invalid(format!("action {at}: {id} is not a user")));
                }
            }
            Action::AddLabel { label_id } | Action::RemoveLabel { label_id } => {
                if !exists(
                    "SELECT 1 FROM label WHERE id = ?1 AND project_id = ?2",
                    *label_id,
                )? {
                    return Err(invalid(format!(
                        "action {at}: label {label_id} is not a label of project {}",
                        project.key
                    )));
                }
            }
            Action::Comment { text } => {
                let len = text.trim().chars().count();
                if len == 0 || len > MAX_COMMENT_CHARS {
                    return Err(invalid(format!(
                        "action {at}: the comment text must be 1-{MAX_COMMENT_CHARS} characters"
                    )));
                }
            }
        }
        actions.push(action);
    }
    Ok(actions)
}

struct Checked {
    name: String,
    trigger: Trigger,
    condition: Value,
    actions: Vec<Action>,
}

fn check(
    conn: &Connection,
    project: &Project,
    name: &str,
    trigger: Trigger,
    condition: Option<Value>,
    actions: &[Value],
) -> Result<Checked, StoreError> {
    let name = clean_name(name)?;
    if !TRIGGERS.contains(&trigger.event.as_str()) {
        return Err(invalid(format!(
            "cannot trigger on {:?}; the events are {}",
            trigger.event,
            TRIGGERS.join(", ")
        )));
    }
    let condition = condition.unwrap_or_else(|| json!({}));
    let parsed = parse_condition(&condition).map_err(|why| invalid(format!("condition: {why}")))?;
    let actions = parse_actions(project, conn, actions)?;
    if parsed == Cond::All(Vec::new())
        && let Some(action) = actions.iter().find(|a| a.writes() == trigger.event)
    {
        return Err(invalid(format!(
            "this rule would trigger itself: it reacts to every {} and an action writes {}; \
             add a condition that stops it",
            trigger.event,
            action.writes()
        )));
    }
    Ok(Checked {
        name,
        trigger,
        condition,
        actions,
    })
}

// ---- storage ----

const RULE_SELECT: &str = "SELECT a.id, p.key, a.name, a.enabled, a.trigger_kind, a.condition_json,
        a.actions_json, a.created_by, a.created, a.updated,
        (SELECT f.time FROM automation_firing f WHERE f.rule_id = a.id ORDER BY f.id DESC LIMIT 1),
        (SELECT f.outcome FROM automation_firing f WHERE f.rule_id = a.id ORDER BY f.id DESC LIMIT 1)
    FROM automation a JOIN project p ON p.id = a.project_id";

fn json_column<T: serde::de::DeserializeOwned>(row: &Row<'_>, at: usize) -> rusqlite::Result<T> {
    let text: String = row.get(at)?;
    serde_json::from_str(&text).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, Box::new(err))
    })
}

fn rule_row(row: &Row<'_>) -> rusqlite::Result<Rule> {
    let last_time: Option<i64> = row.get(10)?;
    let last_outcome: Option<String> = row.get(11)?;
    Ok(Rule {
        id: row.get(0)?,
        project: row.get(1)?,
        name: row.get(2)?,
        enabled: row.get(3)?,
        trigger: Trigger { event: row.get(4)? },
        condition: json_column(row, 5)?,
        actions: json_column(row, 6)?,
        created_by: row.get(7)?,
        created: row.get(8)?,
        updated: row.get(9)?,
        last_firing: last_time
            .zip(last_outcome)
            .map(|(time, outcome)| LastFiring { time, outcome }),
    })
}

pub fn get_rule(conn: &Connection, project_key: &str, id: i64) -> Result<Rule, StoreError> {
    conn.query_row(
        &format!("{RULE_SELECT} WHERE a.id = ?1 AND p.key = ?2"),
        params![id, project_key],
        rule_row,
    )
    .optional()?
    .ok_or_else(|| not_found("automation"))
}

pub fn list_rules(conn: &Connection, project_key: &str) -> Result<Vec<Rule>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(&format!(
        "{RULE_SELECT} WHERE a.project_id = ?1 ORDER BY a.id"
    ))?;
    let rows = stmt.query_map([project.id], rule_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Owners and members manage rules, and so do extensions (their permission is
/// checked where the request enters). Registered agents do not.
fn require_manager(conn: &Connection, actor: &Principal) -> Result<(), StoreError> {
    if actor.role != Role::Agent
        || crate::extensions::extension_of_user(conn, actor.user_id)?.is_some()
    {
        return Ok(());
    }
    Err(Rejection::Forbidden("agents may not manage automations".into()).into())
}

fn rule_payload(rule: &Rule) -> Value {
    json!({
        "name": rule.name,
        "enabled": rule.enabled,
        "trigger": rule.trigger.event,
        "condition": rule.condition,
        "actions": rule.actions,
    })
}

pub fn create_rule(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewRule,
) -> Result<Rule, StoreError> {
    require_manager(tx, actor)?;
    let project = get_project(tx, project_key)?;
    let checked = check(
        tx,
        &project,
        &new.name,
        new.trigger,
        new.condition,
        &new.actions,
    )?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM automation WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE)",
        params![project.id, checked.name],
        |r| r.get(0),
    )?;
    if taken {
        return Err(conflict(format!(
            "project {} already has a rule named {}",
            project.key, checked.name
        )));
    }
    tx.execute(
        "INSERT INTO automation (project_id, name, enabled, trigger_kind, condition_json,
                                 actions_json, since_event, created_by, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            project.id,
            checked.name,
            new.enabled.unwrap_or(true),
            checked.trigger.event,
            checked.condition.to_string(),
            serde_json::to_string(&checked.actions)?,
            events::latest_event_id(tx)?,
            actor.user_id,
            now
        ],
    )?;
    let rule = get_rule(tx, &project.key, tx.last_insert_rowid())?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "automation",
        rule.id,
        "automation.created",
        &rule_payload(&rule),
    )?;
    Ok(rule)
}

pub fn update_rule(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    patch: RulePatch,
) -> Result<Rule, StoreError> {
    require_manager(tx, actor)?;
    let project = get_project(tx, project_key)?;
    let current = get_rule(tx, project_key, id)?;
    let current_actions: Vec<Value> = current
        .actions
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()?;
    let checked = check(
        tx,
        &project,
        patch.name.as_deref().unwrap_or(&current.name),
        patch.trigger.unwrap_or(current.trigger.clone()),
        Some(patch.condition.unwrap_or(current.condition.clone())),
        patch.actions.as_deref().unwrap_or(&current_actions),
    )?;
    let clash: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM automation
                        WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE AND id != ?3)",
        params![project.id, checked.name, id],
        |r| r.get(0),
    )?;
    if clash {
        return Err(conflict(format!(
            "project {} already has a rule named {}",
            project.key, checked.name
        )));
    }
    tx.execute(
        "UPDATE automation SET name = ?1, trigger_kind = ?2, condition_json = ?3,
                               actions_json = ?4, updated = ?5
         WHERE id = ?6",
        params![
            checked.name,
            checked.trigger.event,
            checked.condition.to_string(),
            serde_json::to_string(&checked.actions)?,
            now,
            id
        ],
    )?;
    let rule = get_rule(tx, &project.key, id)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "automation",
        id,
        "automation.updated",
        &rule_payload(&rule),
    )?;
    Ok(rule)
}

/// Turns a rule on or off. Turning it on starts it from the current position
/// of the log. No change, no event.
pub fn set_enabled(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    enabled: bool,
) -> Result<Rule, StoreError> {
    require_manager(tx, actor)?;
    let project = get_project(tx, project_key)?;
    let current = get_rule(tx, project_key, id)?;
    if current.enabled == enabled {
        return Ok(current);
    }
    tx.execute(
        "UPDATE automation SET enabled = ?1, since_event = ?2, updated = ?3 WHERE id = ?4",
        params![enabled, events::latest_event_id(tx)?, now, id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "automation",
        id,
        if enabled {
            "automation.enabled"
        } else {
            "automation.disabled"
        },
        &json!({ "name": current.name }),
    )?;
    get_rule(tx, project_key, id)
}

pub fn delete_rule(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<(), StoreError> {
    require_manager(tx, actor)?;
    let project = get_project(tx, project_key)?;
    let current = get_rule(tx, project_key, id)?;
    tx.execute("DELETE FROM automation WHERE id = ?1", [id])?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        Some(project.id),
        "automation",
        id,
        "automation.deleted",
        &json!({ "name": current.name }),
    )?;
    Ok(())
}

/// Firings of a project, newest first; `rule` narrows to one rule and
/// `before` (a firing id) pages back. `limit` is 1..=200, default 50.
pub fn list_firings(
    conn: &Connection,
    project_key: &str,
    rule: Option<i64>,
    before: Option<i64>,
    limit: Option<i64>,
) -> Result<Vec<Firing>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(
        "SELECT id, rule_id, rule_name, event_id, time, outcome, reason, actions_json, depth
         FROM automation_firing
         WHERE project_id = ?1 AND (?2 IS NULL OR rule_id = ?2) AND (?3 IS NULL OR id < ?3)
         ORDER BY id DESC LIMIT ?4",
    )?;
    let key = project.key.clone();
    let rows = stmt.query_map(
        params![project.id, rule, before, limit.unwrap_or(50).clamp(1, 200)],
        |r| {
            Ok(Firing {
                id: r.get(0)?,
                rule_id: r.get(1)?,
                rule_name: r.get(2)?,
                project: key.clone(),
                event_id: r.get(3)?,
                time: r.get(4)?,
                outcome: r.get(5)?,
                reason: r.get(6)?,
                actions: json_column(r, 7)?,
                depth: r.get(8)?,
            })
        },
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// ---- the engine ----

/// Creates the consumer's cursor if it is missing; it starts at the newest
/// event, so history from before automations existed is not replayed.
pub fn register_consumer(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    events::register_consumer(tx, now, CONSUMER, Start::Latest).map(|_| ())
}

fn actor_principal(tx: &Transaction<'_>, now: i64) -> Result<Principal, StoreError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT user_id FROM automation_actor WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let user_id = match found {
        Some(id) => id,
        None => {
            let mut made = None;
            for n in 0..10 {
                let name = if n == 0 {
                    "automation".to_string()
                } else {
                    format!("automation-{}", n + 1)
                };
                let taken: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM user WHERE name = ?1 COLLATE NOCASE)",
                    [&name],
                    |r| r.get(0),
                )?;
                if !taken {
                    made = Some(auth::create_automation_user(tx, now, &name)?.id);
                    break;
                }
            }
            let id = made.ok_or_else(|| conflict("no free name for the automation user"))?;
            tx.execute(
                "INSERT INTO automation_actor (id, user_id) VALUES (1, ?1)",
                [id],
            )?;
            id
        }
    };
    Ok(Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    })
}

/// Handles the next event after the consumer's cursor, if there is one, and
/// moves the cursor past it, all in the caller's transaction. Returns whether
/// an event was handled; `false` means the consumer is caught up.
pub fn step(tx: &Transaction<'_>, now: i64, limits: Limits) -> Result<bool, StoreError> {
    let cursor = events::get_cursor(tx, CONSUMER)?;
    let live: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM automation WHERE enabled = 1)",
        [],
        |r| r.get(0),
    )?;
    if !live {
        // Nothing can fire; skip ahead in one write.
        let latest = events::latest_event_id(tx)?;
        if latest > cursor.last_event_id {
            events::ack_background(tx, now, CONSUMER, latest)?;
        }
        return Ok(false);
    }
    let next = events::read_events(tx, cursor.last_event_id, Some(1), &EventFilter::default())?;
    let Some(event) = next.first() else {
        return Ok(false);
    };
    process_event(tx, now, limits, event)?;
    events::ack_background(tx, now, CONSUMER, event.id)?;
    Ok(true)
}

struct Origin {
    depth: i64,
    chain: Vec<i64>,
}

fn origin_of(conn: &Connection, event_id: i64) -> Result<Origin, StoreError> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT depth, chain FROM automation_origin WHERE event_id = ?1",
            [event_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match found {
        Some((depth, chain)) => Origin {
            depth,
            chain: serde_json::from_str(&chain)?,
        },
        None => Origin {
            depth: 0,
            chain: Vec::new(),
        },
    })
}

/// Fires the rules `event` triggers. Safe to call again for the same event: a
/// rule that already has a firing row for it is skipped.
pub fn process_event(
    tx: &Transaction<'_>,
    now: i64,
    limits: Limits,
    event: &Event,
) -> Result<(), StoreError> {
    let Some(project_id) = event.project_id else {
        return Ok(());
    };
    if event.kind.starts_with("automation.") {
        return Ok(());
    }
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM automation
             WHERE project_id = ?1 AND trigger_kind = ?2 AND enabled = 1 AND since_event < ?3
             ORDER BY id",
        )?;
        stmt.query_map(params![project_id, event.kind, event.id], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    if ids.is_empty() {
        return Ok(());
    }
    let key: String = tx.query_row("SELECT key FROM project WHERE id = ?1", [project_id], |r| {
        r.get(0)
    })?;
    let facts = facts_of(tx, event)?;
    let origin = origin_of(tx, event.id)?;
    for id in ids {
        let rule = get_rule(tx, &key, id)?;
        let done: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM automation_firing WHERE rule_id = ?1 AND event_id = ?2)",
            params![id, event.id],
            |r| r.get(0),
        )?;
        if done {
            continue;
        }
        let cond = match parse_condition(&rule.condition) {
            Ok(cond) => cond,
            Err(why) => {
                log(
                    tx,
                    now,
                    &rule,
                    event,
                    &origin,
                    "failed",
                    &format!("the condition is invalid: {why}"),
                    &[],
                )?;
                continue;
            }
        };
        if !facts.holds(&cond) {
            continue;
        }
        if origin.chain.contains(&rule.id) {
            log(
                tx,
                now,
                &rule,
                event,
                &origin,
                "refused",
                "loop: this event was caused by this rule",
                &[],
            )?;
            continue;
        }
        if origin.depth >= limits.max_depth {
            log(
                tx,
                now,
                &rule,
                event,
                &origin,
                "refused",
                &format!(
                    "loop: the chain of automations is already {} deep, the limit",
                    origin.depth
                ),
                &[],
            )?;
            continue;
        }
        let recent: i64 = tx.query_row(
            "SELECT COUNT(*) FROM automation_firing
             WHERE rule_id = ?1 AND outcome = 'fired' AND time > ?2",
            params![rule.id, now - MINUTE_MS],
            |r| r.get(0),
        )?;
        if recent >= limits.per_minute {
            warn_rate(tx, now, &rule, limits)?;
            log(
                tx,
                now,
                &rule,
                event,
                &origin,
                "refused",
                &format!(
                    "rate limit: {} firings in the last minute",
                    limits.per_minute
                ),
                &[],
            )?;
            continue;
        }
        fire(tx, now, &rule, event, &facts, &origin)?;
    }
    Ok(())
}

fn warn_rate(
    tx: &Transaction<'_>,
    now: i64,
    rule: &Rule,
    limits: Limits,
) -> Result<(), StoreError> {
    let recently: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM event
                        WHERE kind = 'automation.rate_limited' AND entity_id = ?1 AND time > ?2)",
        params![rule.id, now - MINUTE_MS],
        |r| r.get(0),
    )?;
    if recently {
        return Ok(());
    }
    let project_id: i64 = tx.query_row(
        "SELECT project_id FROM automation WHERE id = ?1",
        [rule.id],
        |r| r.get(0),
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        "automation",
        rule.id,
        "automation.rate_limited",
        &json!({ "name": rule.name, "per_minute": limits.per_minute }),
    )
}

fn fire(
    tx: &Transaction<'_>,
    now: i64,
    rule: &Rule,
    event: &Event,
    facts: &Facts,
    origin: &Origin,
) -> Result<(), StoreError> {
    let actor = actor_principal(tx, now)?;
    let before = events::latest_event_id(tx)?;
    tx.execute_batch("SAVEPOINT automation_fire")?;
    let applied = apply_all(tx, now, &actor, rule, event, facts);
    match applied {
        Ok(()) => {
            tx.execute_batch("RELEASE automation_fire")?;
            let mut chain = origin.chain.clone();
            chain.push(rule.id);
            let chain = serde_json::to_string(&chain)?;
            tx.execute(
                "INSERT INTO automation_origin (event_id, source_event_id, depth, chain)
                 SELECT id, ?1, ?2, ?3 FROM event WHERE id > ?4",
                params![event.id, origin.depth + 1, chain, before],
            )?;
            log(tx, now, rule, event, origin, "fired", "", &rule.actions)?;
            crate::failpoints::hit(crate::failpoints::Point::AutomationMidFire);
            Ok(())
        }
        Err(err) => {
            tx.execute_batch("ROLLBACK TO automation_fire; RELEASE automation_fire")?;
            let (outcome, why) = match &err {
                StoreError::Rejected(Rejection::Conflict(why) | Rejection::Forbidden(why)) => {
                    ("refused", why.clone())
                }
                StoreError::Rejected(other) => ("failed", other.to_string()),
                other => ("failed", other.to_string()),
            };
            log(tx, now, rule, event, origin, outcome, &why, &[])
        }
    }
}

fn render(text: &str, rule: &Rule, facts: &Facts, actor_name: &str) -> String {
    let (issue, title) = facts
        .issue
        .as_ref()
        .map_or((String::new(), String::new()), |i| {
            (i.identifier.clone(), i.title.clone())
        });
    text.replace("{issue}", &issue)
        .replace("{title}", &title)
        .replace("{actor}", actor_name)
        .replace("{rule}", &rule.name)
}

fn apply_all(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    rule: &Rule,
    event: &Event,
    facts: &Facts,
) -> Result<(), StoreError> {
    let Some(issue) = &facts.issue else {
        return Err(not_found("issue of the event"));
    };
    let key = &rule.project;
    let actor_name: String = match event.actor {
        Some(id) => tx
            .query_row("SELECT name FROM user WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| "someone".into()),
        None => "someone".into(),
    };
    for action in &rule.actions {
        match action {
            Action::Move { column_id } => {
                crate::issues::move_issue(
                    tx,
                    now,
                    actor,
                    key,
                    issue.number,
                    MoveTarget {
                        column_id: *column_id,
                        ..MoveTarget::default()
                    },
                )?;
            }
            Action::Assign { assignee_id } => {
                crate::issues::update_issue(
                    tx,
                    now,
                    actor,
                    key,
                    issue.number,
                    IssuePatch {
                        assignee_id: Some(*assignee_id),
                        ..IssuePatch::default()
                    },
                )?;
            }
            Action::AddLabel { label_id } | Action::RemoveLabel { label_id } => {
                let current: Vec<i64> = {
                    let mut stmt = tx.prepare(
                        "SELECT label_id FROM issue_label WHERE issue_id = ?1 ORDER BY label_id",
                    )?;
                    stmt.query_map([event.entity_id], |r| r.get(0))?
                        .collect::<Result<_, _>>()?
                };
                let mut set: BTreeSet<i64> = current.into_iter().collect();
                if matches!(action, Action::AddLabel { .. }) {
                    set.insert(*label_id);
                } else {
                    set.remove(label_id);
                }
                crate::issues::update_issue(
                    tx,
                    now,
                    actor,
                    key,
                    issue.number,
                    IssuePatch {
                        labels: Some(set.into_iter().collect()),
                        ..IssuePatch::default()
                    },
                )?;
            }
            Action::Comment { text } => {
                crate::comments::add_comment(
                    tx,
                    now,
                    actor,
                    key,
                    issue.number,
                    crate::comments::NewComment {
                        body: render(text, rule, facts, &actor_name),
                        parent: None,
                    },
                )?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn log(
    tx: &Transaction<'_>,
    now: i64,
    rule: &Rule,
    event: &Event,
    origin: &Origin,
    outcome: &str,
    reason: &str,
    actions: &[Action],
) -> Result<(), StoreError> {
    let project_id: i64 = tx.query_row(
        "SELECT project_id FROM automation WHERE id = ?1",
        [rule.id],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO automation_firing (rule_id, rule_name, project_id, event_id, time, outcome,
                                        reason, actions_json, depth)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            rule.id,
            rule.name,
            project_id,
            event.id,
            now,
            outcome,
            reason,
            serde_json::to_string(actions)?,
            origin.depth + 1
        ],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        "automation",
        rule.id,
        if outcome == "fired" {
            "automation.fired"
        } else {
            "automation.refused"
        },
        &json!({
            "name": rule.name,
            "event_id": event.id,
            "outcome": outcome,
            "reason": reason,
            "depth": origin.depth + 1,
        }),
    )
}
