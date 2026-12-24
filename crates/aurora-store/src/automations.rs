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
//! | `run_agent`, `run_agent_id`, `run_outcome` | the run of a `run.*` event: the agent's name and registry id, and the run's outcome (`success`, `failed`, `interrupted`, `canceled`, `stopped_by_budget`, `needs_person`, `limit_reached`; `succeeded` is accepted for `success`) |
//! | `payload.<name>[.<name>...]` | a field of the event's payload (at most 5 names) |
//!
//! A field that does not exist for this event (`to_column_id` on a comment,
//! `run_outcome` on an issue event) makes the comparison false, whatever the
//! operator, so `ne` does not match it. For a `run.*` event the issue fields
//! describe the issue the run works on.
//!
//! # Triggers
//!
//! [`TRIGGERS`]: issue, comment and link events, the run events
//! `run.finished` and `run.limit_hit`, and `initiative.completed`. A rule only
//! ever sees events of its own project, and never a workflow's note about a
//! limit or a refusal.
//!
//! `initiative.completed` has no card of its own, so the issue fields of a
//! condition are false for it (its `payload.title`, `payload.marked` and
//! `payload.cards` can be compared). Its rules may use `create_card`, and every
//! action that needs a card must come after it and acts on the new card; other
//! combinations are refused when the rule is saved. An initiative completing
//! again with a card a rule made in it still open or done counts as caused by
//! that rule, so the rule does not fire on it again (the loop check below).
//!
//! # Actions
//!
//! `{"kind": "move", "column_id": n}`, `{"kind": "assign", "assignee_id": n or
//! null}`, `{"kind": "add_label", "label_id": n}`, `{"kind": "remove_label",
//! "label_id": n}`, `{"kind": "comment", "text": "..."}` and
//! `{"kind": "start_agent", "agent": "name", "context": "name"}` (`context` is
//! optional), and, on `initiative.completed` only, `{"kind": "create_card",
//! "title": "...", "column_id": n, "type_id": n, "in_initiative": bool}`
//! (`type_id` is needed when the project has several types; `in_initiative`
//! defaults to true and puts the card in the initiative). The comment text and
//! the card title may use `{issue}`, `{title}`, `{initiative}`, `{actor}` and
//! `{rule}`; it is plain text, never code. Actions only touch the rule's own
//! project and the issue of the event. `start_agent` starts the agent on that
//! issue through the same path as an assignment (queue, budgets, the agent's
//! project list and context rules apply); the agent must be registered for the
//! rule's project. If one action is refused or fails, none of the rule's
//! actions stays applied and the firing is logged as `refused` or `failed`.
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
use crate::projects::{
    Project, Rejection, UnderLimits, conflict, emit_as, get_project, invalid, not_found,
};
use crate::runs;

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
    "issue.removal_requested",
    "comment.created",
    "link.added",
    "link.removed",
    "run.finished",
    "run.limit_hit",
    crate::initiatives::COMPLETED_KIND,
];

/// The trigger whose event has no card of its own: its actions that need a
/// card act on the card its `create_card` made.
const CARDLESS_TRIGGER: &str = crate::initiatives::COMPLETED_KIND;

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

/// Written `{"event": "issue.moved"}`, or just `"issue.moved"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "TriggerForm")]
pub struct Trigger {
    pub event: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TriggerForm {
    Short(String),
    Full { event: String },
}

impl From<TriggerForm> for Trigger {
    fn from(form: TriggerForm) -> Self {
        match form {
            TriggerForm::Short(event) | TriggerForm::Full { event } => Trigger { event },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Move {
        column_id: i64,
    },
    Assign {
        assignee_id: Option<i64>,
    },
    AddLabel {
        label_id: i64,
    },
    RemoveLabel {
        label_id: i64,
    },
    Comment {
        text: String,
    },
    StartAgent {
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
    },
    CreateCard {
        title: String,
        column_id: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        type_id: Option<i64>,
        #[serde(default = "yes", skip_serializing_if = "is_yes")]
        in_initiative: bool,
    },
}

fn yes() -> bool {
    true
}

fn is_yes(value: &bool) -> bool {
    *value
}

impl Action {
    /// The event kind this action writes.
    fn writes(&self) -> &'static str {
        match self {
            Action::CreateCard { .. } => "issue.created",
            Action::Move { .. } => "issue.moved",
            Action::Assign { .. } | Action::AddLabel { .. } | Action::RemoveLabel { .. } => {
                "issue.updated"
            }
            Action::Comment { .. } => "comment.created",
            Action::StartAgent { .. } => "run.created",
        }
    }
}

/// What an automation asks of the runner to start an agent on an issue.
pub struct StartAgent<'a> {
    pub agent_id: i64,
    pub project: &'a str,
    pub number: i64,
    /// The event the rule fired on: starting twice for it is one run.
    pub trigger_event_id: i64,
    /// The automation user.
    pub actor: i64,
    pub context_name: Option<&'a str>,
}

/// Starts runs for the `start_agent` action. The server's runner implements it
/// with the path an assignment uses (queue, limits, context choice, first
/// message), inside the transaction of the firing. The caller launches the
/// processes of the runs [`step_with`] returns once that transaction commits.
pub trait RunStarter {
    fn start(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartAgent<'_>,
    ) -> Result<runs::Created, StoreError>;
}

/// For callers that run no agents: `start_agent` is refused.
struct NoRunner;

impl RunStarter for NoRunner {
    fn start(
        &self,
        _tx: &Transaction<'_>,
        _now: i64,
        _request: &StartAgent<'_>,
    ) -> Result<runs::Created, StoreError> {
        Err(conflict("this server cannot start agents"))
    }
}

/// What one pass of the engine needs besides the transaction.
struct Engine<'a> {
    limits: Limits,
    starter: &'a dyn RunStarter,
    /// Runs the firings of this pass created, for the caller to launch.
    started: Vec<runs::Created>,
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
    RunAgent,
    RunAgentId,
    RunOutcome,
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
        "run_agent" => Field::RunAgent,
        "run_agent_id" => Field::RunAgentId,
        "run_outcome" => Field::RunOutcome,
        _ => {
            let Some(path) = name.strip_prefix("payload.") else {
                return Err(format!(
                    "unknown field {name:?}; use column_id, state_type, from_column_id, \
                     to_column_id, from_state_type, to_state_type, assignee_id, type_id, \
                     priority, title, labels, actor_id, run_agent, run_agent_id, run_outcome \
                     or payload.<name>"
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

/// Whether `value` is a condition of the grammar above, for definitions that
/// reuse it.
pub(crate) fn check_condition(value: &Value) -> Result<(), String> {
    parse_condition(value).map(|_| ())
}

/// The first field of `value` that is about a card (`column_id`, `title`,
/// `labels`...), for definitions whose event has no card. A condition that
/// cannot be read has none: [`check_condition`] says why.
pub(crate) fn card_field_in(value: &Value) -> Option<String> {
    fn walk(cond: &Cond) -> Option<String> {
        match cond {
            Cond::All(parts) | Cond::Any(parts) => parts.iter().find_map(walk),
            Cond::Not(inner) => walk(inner),
            Cond::Leaf { field, .. } => match field {
                Field::ColumnId => Some("column_id"),
                Field::StateType => Some("state_type"),
                Field::FromColumnId => Some("from_column_id"),
                Field::ToColumnId => Some("to_column_id"),
                Field::FromStateType => Some("from_state_type"),
                Field::ToStateType => Some("to_state_type"),
                Field::AssigneeId => Some("assignee_id"),
                Field::TypeId => Some("type_id"),
                Field::Priority => Some("priority"),
                Field::Title => Some("title"),
                Field::Labels => Some("labels"),
                _ => None,
            }
            .map(String::from),
        }
    }
    parse_condition(value).ok().as_ref().and_then(walk)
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
    let value = match field {
        Field::RunOutcome => current_outcome_words(value),
        _ => value.clone(),
    };
    Ok(Cond::Leaf { field, op, value })
}

/// `run_outcome` used to compare run statuses; `succeeded` is still accepted
/// and means `success` (the other old words are outcome names too).
fn current_outcome_words(value: &Value) -> Value {
    match value {
        Value::String(word) if word == "succeeded" => json!("success"),
        Value::Array(items) => Value::Array(items.iter().map(current_outcome_words).collect()),
        other => other.clone(),
    }
}

/// What a condition is evaluated against.
struct Facts {
    issue: Option<IssueFacts>,
    from_state: Option<String>,
    to_state: Option<String>,
    actor: Option<i64>,
    run: Option<RunFacts>,
    /// The name of the initiative of an initiative event.
    initiative: Option<String>,
    payload: Value,
}

struct RunFacts {
    agent_id: i64,
    agent_name: String,
    outcome: String,
}

struct IssueFacts {
    id: i64,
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
            Field::RunAgent => self.run.as_ref().map(|r| json!(r.agent_name)),
            Field::RunAgentId => self.run.as_ref().map(|r| json!(r.agent_id)),
            Field::RunOutcome => self.run.as_ref().map(|r| json!(r.outcome)),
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

fn run_facts(conn: &Connection, run_id: i64) -> Result<Option<(i64, RunFacts)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT r.issue_id, r.agent_id, u.name, COALESCE(r.outcome, r.status)
             FROM run r JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
             WHERE r.id = ?1",
            [run_id],
            |r| {
                Ok((
                    r.get(0)?,
                    RunFacts {
                        agent_id: r.get(1)?,
                        agent_name: r.get(2)?,
                        outcome: r.get(3)?,
                    },
                ))
            },
        )
        .optional()?)
}

fn facts_of(conn: &Connection, event: &Event) -> Result<Facts, StoreError> {
    let (issue_id, run) = match event.entity_kind.as_str() {
        "issue" => (Some(event.entity_id), None),
        "run" => match run_facts(conn, event.entity_id)? {
            Some((issue_id, run)) => (Some(issue_id), Some(run)),
            None => (None, None),
        },
        // A failed batch item: its own card, and the run which marked it.
        "workflow" if event.kind == "workflow.item_failed" => {
            let run = match event.payload["run_id"].as_i64() {
                Some(id) => run_facts(conn, id)?.map(|(_, run)| run),
                None => None,
            };
            (event.payload["issue_id"].as_i64(), run)
        }
        _ => (None, None),
    };
    let issue = if let Some(issue_id) = issue_id {
        conn.query_row(
            "SELECT i.number, p.key, i.title, i.column_id, c.state_type, i.assignee_id,
                    i.type_id, i.priority
             FROM issue i JOIN project p ON p.id = i.project_id
                          JOIN \"column\" c ON c.id = i.column_id
             WHERE i.id = ?1",
            [issue_id],
            |r| {
                let number: i64 = r.get(0)?;
                let key: String = r.get(1)?;
                Ok(IssueFacts {
                    id: issue_id,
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
                .query_map([issue.id], |r| r.get(0))?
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
        run,
        initiative: if event.entity_kind == "initiative" {
            event.payload["title"].as_str().map(String::from)
        } else {
            None
        },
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

fn agent_by_name(conn: &Connection, name: &str) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id
             WHERE u.name = ?1 COLLATE NOCASE",
            [name],
            |r| r.get(0),
        )
        .optional()?)
}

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
            Action::StartAgent { agent, context } => {
                let Some(agent_id) = agent_by_name(conn, agent)? else {
                    return Err(invalid(format!(
                        "action {at}: {agent:?} is not a registered agent"
                    )));
                };
                let allowed: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM agent_project WHERE agent_id = ?1 AND project_id = ?2)",
                    params![agent_id, project.id],
                    |r| r.get(0),
                )?;
                if !allowed {
                    return Err(invalid(format!(
                        "action {at}: agent {agent} is not registered for project {}",
                        project.key
                    )));
                }
                if let Some(name) = context {
                    let len = name.trim().chars().count();
                    if len == 0 || len > 100 || name.chars().any(char::is_control) {
                        return Err(invalid(format!(
                            "action {at}: the context name must be 1-100 characters"
                        )));
                    }
                }
            }
            Action::CreateCard {
                title,
                column_id,
                type_id,
                ..
            } => {
                let len = title.trim().chars().count();
                if len == 0 || len > crate::issues::MAX_TITLE_CHARS {
                    return Err(invalid(format!(
                        "action {at}: the card title must be 1-{} characters",
                        crate::issues::MAX_TITLE_CHARS
                    )));
                }
                if !exists(
                    "SELECT 1 FROM \"column\" WHERE id = ?1 AND project_id = ?2",
                    *column_id,
                )? {
                    return Err(invalid(format!(
                        "action {at}: column {column_id} is not a column of project {}",
                        project.key
                    )));
                }
                if let Some(type_id) = type_id
                    && !exists(
                        "SELECT 1 FROM issue_type WHERE id = ?1 AND project_id = ?2",
                        *type_id,
                    )?
                {
                    return Err(invalid(format!(
                        "action {at}: type {type_id} is not an issue type of project {}",
                        project.key
                    )));
                }
            }
        }
        actions.push(action);
    }
    Ok(actions)
}

pub(crate) struct Checked {
    pub(crate) name: String,
    pub(crate) trigger: Trigger,
    pub(crate) condition: Value,
    pub(crate) actions: Vec<Action>,
}

/// `create_card` belongs to the trigger without a card, at most once; there,
/// every action that needs a card must come after it.
fn check_card_actions(trigger: &Trigger, actions: &[Action]) -> Result<(), StoreError> {
    let cardless = trigger.event == CARDLESS_TRIGGER;
    let mut has_card = false;
    for (n, action) in actions.iter().enumerate() {
        let at = n + 1;
        if matches!(action, Action::CreateCard { .. }) {
            if !cardless {
                return Err(invalid(format!(
                    "action {at}: create_card is only for rules on {CARDLESS_TRIGGER}; \
                     a {} event already has its card",
                    trigger.event
                )));
            }
            if has_card {
                return Err(invalid(format!(
                    "action {at}: a rule creates at most one card"
                )));
            }
            has_card = true;
        } else if cardless && !has_card {
            let value = serde_json::to_value(action)?;
            let kind = value["kind"].as_str().unwrap_or("this action");
            return Err(invalid(format!(
                "action {at}: {kind} needs a card, and a {CARDLESS_TRIGGER} event has none; \
                 put a create_card before it"
            )));
        }
    }
    Ok(())
}

pub(crate) fn check(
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
    check_card_actions(&trigger, &actions)?;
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
    if parsed == Cond::All(Vec::new())
        && trigger.event.starts_with("run.")
        && actions
            .iter()
            .any(|a| matches!(a, Action::StartAgent { .. }))
    {
        return Err(invalid(format!(
            "this rule would start a run every time a run ends ({}); add a condition \
             (for example on run_agent or run_outcome)",
            trigger.event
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
/// checked where the request enters). An agent does only when its registry
/// entry has `manage_automations` and the project is on its list.
pub(crate) fn require_manager(
    conn: &Connection,
    actor: &Principal,
    project: &Project,
) -> Result<(), StoreError> {
    if actor.role != Role::Agent
        || crate::extensions::extension_of_user(conn, actor.user_id)?.is_some()
    {
        return Ok(());
    }
    let allowed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent a JOIN agent_project ap ON ap.agent_id = a.id
                        WHERE a.user_id = ?1 AND a.manage_automations = 1 AND a.enabled = 1
                          AND ap.project_id = ?2)",
        params![actor.user_id, project.id],
        |r| r.get(0),
    )?;
    if allowed {
        return Ok(());
    }
    Err(Rejection::Forbidden(
        "this agent may not manage automations: an owner must turn on manage_automations \
         for it, and the project must be on its list"
            .into(),
    )
    .into())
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

/// [`require_manager`] for a project given by key, for the calls that only
/// read (the dry run and the page).
pub fn require_manager_of(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
) -> Result<(), StoreError> {
    let project = get_project(conn, project_key)?;
    require_manager(conn, actor, &project)
}

pub fn create_rule(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewRule,
) -> Result<Rule, StoreError> {
    let project = get_project(tx, project_key)?;
    require_manager(tx, actor, &project)?;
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
    let project = get_project(tx, project_key)?;
    require_manager(tx, actor, &project)?;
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
    let project = get_project(tx, project_key)?;
    require_manager(tx, actor, &project)?;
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
    let project = get_project(tx, project_key)?;
    require_manager(tx, actor, &project)?;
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

// ---- the dry run ----

/// What to try: a rule (a new definition, or a saved one by id) against an
/// event of the project (`event_id`) or an issue as it is now (`issue`, its
/// number; the event is taken to be the rule's trigger just having happened).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestRequest {
    pub rule: Option<NewRule>,
    pub rule_id: Option<i64>,
    pub event_id: Option<i64>,
    pub issue: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TestResult {
    /// The event is of the kind the rule triggers on.
    pub trigger_matches: bool,
    /// The rule would fire: the trigger matches and the condition holds.
    pub matches: bool,
    /// The actions that would run, in order (comment text as it would be
    /// written); empty unless `matches`.
    pub actions: Vec<Value>,
    pub notes: Vec<String>,
}

/// Evaluates a rule against an event without changing anything: nothing is
/// written, not even a firing, and no agent is started.
pub fn test_rule(
    conn: &Connection,
    project_key: &str,
    request: TestRequest,
) -> Result<TestResult, StoreError> {
    test_with(conn, project_key, request, get_rule)
}

/// [`test_rule`] with `saved` giving the rule a request names by id.
pub(crate) fn test_with(
    conn: &Connection,
    project_key: &str,
    request: TestRequest,
    saved: fn(&Connection, &str, i64) -> Result<Rule, StoreError>,
) -> Result<TestResult, StoreError> {
    let project = get_project(conn, project_key)?;
    let (name, trigger, condition, actions) = match (request.rule, request.rule_id) {
        (Some(new), None) => {
            let c = check(
                conn,
                &project,
                &new.name,
                new.trigger,
                new.condition,
                &new.actions,
            )?;
            (c.name, c.trigger, c.condition, c.actions)
        }
        (None, Some(id)) => {
            let rule = saved(conn, project_key, id)?;
            (rule.name, rule.trigger, rule.condition, rule.actions)
        }
        _ => return Err(invalid("give exactly one of rule and rule_id")),
    };
    let cond = parse_condition(&condition).map_err(|why| invalid(format!("condition: {why}")))?;
    let mut notes = Vec::new();
    let event = match (request.event_id, request.issue) {
        (Some(id), None) => {
            let found =
                events::read_events(conn, id.saturating_sub(1), Some(1), &EventFilter::default())?;
            match found.into_iter().next() {
                Some(event) if event.id == id && event.project_id == Some(project.id) => event,
                _ => return Err(not_found("event")),
            }
        }
        (None, Some(number)) => {
            let issue_id: Option<i64> = conn
                .query_row(
                    "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
                    params![project.id, number],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(issue_id) = issue_id else {
                return Err(not_found("issue"));
            };
            if trigger.event.starts_with("run.") {
                notes.push(
                    "a sample issue has no run: conditions on run_agent, run_agent_id and \
                     run_outcome are false; try an event id of a run event"
                        .to_string(),
                );
            }
            if trigger.event == CARDLESS_TRIGGER {
                notes.push(format!(
                    "a sample issue is not an initiative: payload fields are missing; try an \
                     event id of a {CARDLESS_TRIGGER} event"
                ));
            }
            Event {
                id: 0,
                project_id: Some(project.id),
                project: Some(project.key.clone()),
                kind: trigger.event.clone(),
                entity_kind: "issue".into(),
                entity_id: issue_id,
                actor: None,
                payload: json!({}),
                created: 0,
            }
        }
        _ => return Err(invalid("give exactly one of event_id and issue")),
    };
    let trigger_matches = event.kind == trigger.event;
    if !trigger_matches {
        notes.push(format!(
            "the event is {} but the rule triggers on {}",
            event.kind, trigger.event
        ));
    }
    let facts = facts_of(conn, &event)?;
    let holds = facts.holds(&cond);
    if trigger_matches && !holds {
        notes.push("the condition does not hold for this event".to_string());
    }
    let matches = trigger_matches && holds;
    let mut would_run = Vec::new();
    if matches {
        let actor_name = actor_name_of(conn, &event)?;
        let mut card = card_of(&facts);
        for action in &actions {
            let mut value = serde_json::to_value(action)?;
            let rendered = match action {
                Action::Comment { text } => {
                    Some(render(text, &name, card.as_ref(), &facts, &actor_name))
                }
                Action::CreateCard { title, .. } => {
                    let title = render(title, &name, None, &facts, &actor_name);
                    // The card does not exist yet: later actions name it by title.
                    card = Some(Card {
                        id: 0,
                        number: 0,
                        identifier: String::new(),
                        title: title.clone(),
                    });
                    Some(title)
                }
                _ => None,
            };
            if let (Some(rendered), Some(map)) = (rendered, value.as_object_mut()) {
                map.insert("rendered".into(), json!(rendered));
            }
            would_run.push(value);
        }
    }
    Ok(TestResult {
        trigger_matches,
        matches,
        actions: would_run,
        notes,
    })
}

// ---- the engine ----

/// Creates the consumer's cursor if it is missing; it starts at the newest
/// event, so history from before automations existed is not replayed.
pub fn register_consumer(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    events::register_consumer(tx, now, CONSUMER, Start::Latest).map(|_| ())
}

pub(crate) fn actor_principal(tx: &Transaction<'_>, now: i64) -> Result<Principal, StoreError> {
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
    step_with(tx, now, limits, &NoRunner).map(|(more, _)| more)
}

/// [`step`] where `start_agent` starts runs through `starter`. Also returns
/// the runs the pass created: launch them once the transaction has committed
/// (a run that is not launched is found by the runner's start-up checks).
pub fn step_with(
    tx: &Transaction<'_>,
    now: i64,
    limits: Limits,
    starter: &dyn RunStarter,
) -> Result<(bool, Vec<runs::Created>), StoreError> {
    let mut engine = Engine {
        limits,
        starter,
        started: Vec::new(),
    };
    let more = step_engine(tx, now, &mut engine)?;
    Ok((more, engine.started))
}

fn step_engine(
    tx: &Transaction<'_>,
    now: i64,
    engine: &mut Engine<'_>,
) -> Result<bool, StoreError> {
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
    process_with(tx, now, engine, event)?;
    events::ack_background(tx, now, CONSUMER, event.id)?;
    Ok(true)
}

struct Origin {
    depth: i64,
    chain: Vec<i64>,
}

/// The chain of firings that caused `event`: recorded for the events a firing
/// wrote, and, for a run event, for the run a firing started (the run ends
/// long after the firing, so its events are not written by it).
fn origin_of(conn: &Connection, event: &Event) -> Result<Origin, StoreError> {
    let mut found: Option<(i64, String)> = conn
        .query_row(
            "SELECT depth, chain FROM automation_origin WHERE event_id = ?1",
            [event.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if found.is_none() && event.entity_kind == "run" {
        found = conn
            .query_row(
                "SELECT depth, chain FROM automation_run_origin WHERE run_id = ?1",
                [event.entity_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
    }
    let mut origin = match found {
        Some((depth, chain)) => Origin {
            depth,
            chain: serde_json::from_str(&chain)?,
        },
        None => Origin {
            depth: 0,
            chain: Vec::new(),
        },
    };
    if event.kind == CARDLESS_TRIGGER && event.entity_kind == "initiative" {
        // Whoever finishes them, an initiative completes again through the
        // cards rules made in it: that completion is caused by those rules.
        let mut stmt = conn.prepare(
            "SELECT o.depth, o.chain
             FROM issue i
             JOIN event e ON e.entity_kind = 'issue' AND e.entity_id = i.id
                         AND e.kind = 'issue.created'
             JOIN automation_origin o ON o.event_id = e.id
             WHERE i.initiative_id = ?1 AND i.archived = 0",
        )?;
        let rows = stmt
            .query_map([event.entity_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (depth, chain) in rows {
            origin.depth = origin.depth.max(depth);
            for rule in serde_json::from_str::<Vec<i64>>(&chain)? {
                if !origin.chain.contains(&rule) {
                    origin.chain.push(rule);
                }
            }
        }
    }
    Ok(origin)
}

/// Fires the rules `event` triggers. Safe to call again for the same event: a
/// rule that already has a firing row for it is skipped.
pub fn process_event(
    tx: &Transaction<'_>,
    now: i64,
    limits: Limits,
    event: &Event,
) -> Result<(), StoreError> {
    let mut engine = Engine {
        limits,
        starter: &NoRunner,
        started: Vec::new(),
    };
    process_with(tx, now, &mut engine, event)
}

fn process_with(
    tx: &Transaction<'_>,
    now: i64,
    engine: &mut Engine<'_>,
    event: &Event,
) -> Result<(), StoreError> {
    let limits = engine.limits;
    let Some(project_id) = event.project_id else {
        return Ok(());
    };
    if event.kind.starts_with("automation.") || crate::projects::is_imported(&event.payload) {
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
    if ids.is_empty() || crate::workflow_engine::is_own_note(tx, project_id, event)? {
        return Ok(());
    }
    let key: String = tx.query_row("SELECT key FROM project WHERE id = ?1", [project_id], |r| {
        r.get(0)
    })?;
    let facts = facts_of(tx, event)?;
    let origin = origin_of(tx, event)?;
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
            warn_rate(tx, now, project_id, &rule, limits.per_minute)?;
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
        fire(tx, now, engine, &rule, event, &facts, &origin)?;
    }
    Ok(())
}

/// Writes `automation.rate_limited`, at most once a minute per rule.
pub(crate) fn warn_rate(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    rule: &Rule,
    per_minute: i64,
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
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        "automation",
        rule.id,
        "automation.rate_limited",
        &json!({ "name": rule.name, "per_minute": per_minute }),
    )
}

fn fire(
    tx: &Transaction<'_>,
    now: i64,
    engine: &mut Engine<'_>,
    rule: &Rule,
    event: &Event,
    facts: &Facts,
    origin: &Origin,
) -> Result<(), StoreError> {
    let actor = actor_principal(tx, now)?;
    let before = events::latest_event_id(tx)?;
    let started_before = engine.started.len();
    // What answers a limited run or a workflow's work stays under its limits
    // and on its path.
    let carried = crate::workflow_limits::answering(tx, event)?;
    let behind = crate::workflow_engine::firing_behind(tx, event)?;
    tx.execute_batch("SAVEPOINT automation_fire")?;
    // Before the actions: a run started for the event takes its mark from this.
    if let Some(firing) = behind {
        crate::workflow_engine::follow(tx, firing, event.id, event.id)?;
    }
    let applied = {
        let _under = carried.map(|limits| UnderLimits::enter(Some(limits)));
        apply_all(tx, now, engine, &actor, rule, event, facts)
    };
    match applied {
        Ok(()) => {
            if let Some(firing) = behind {
                let last = events::latest_event_id(tx)?;
                crate::workflow_engine::follow(tx, firing, before.saturating_add(1), last)?;
            }
            tx.execute_batch("RELEASE automation_fire")?;
            let mut chain = origin.chain.clone();
            chain.push(rule.id);
            let chain = serde_json::to_string(&chain)?;
            tx.execute(
                "INSERT INTO automation_origin (event_id, source_event_id, depth, chain)
                 SELECT id, ?1, ?2, ?3 FROM event WHERE id > ?4",
                params![event.id, origin.depth + 1, chain, before],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO automation_run_origin (run_id, depth, chain)
                 SELECT entity_id, ?1, ?2 FROM event WHERE id > ?3 AND kind = 'run.created'",
                params![origin.depth + 1, chain, before],
            )?;
            log(tx, now, rule, event, origin, "fired", "", &rule.actions)?;
            crate::failpoints::hit(crate::failpoints::Point::AutomationMidFire);
            Ok(())
        }
        Err(err) => {
            tx.execute_batch("ROLLBACK TO automation_fire; RELEASE automation_fire")?;
            engine.started.truncate(started_before);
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

fn actor_name_of(conn: &Connection, event: &Event) -> Result<String, StoreError> {
    Ok(match event.actor {
        Some(id) => conn
            .query_row("SELECT name FROM user WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| "someone".into()),
        None => "someone".into(),
    })
}

/// The card the actions of a firing work on: the event's own, or the one its
/// `create_card` made.
struct Card {
    id: i64,
    number: i64,
    identifier: String,
    title: String,
}

fn render(
    text: &str,
    rule_name: &str,
    card: Option<&Card>,
    facts: &Facts,
    actor_name: &str,
) -> String {
    let (issue, title) = card.map_or(("", ""), |c| (c.identifier.as_str(), c.title.as_str()));
    let initiative = facts.initiative.as_deref().unwrap_or("");
    text.replace("{issue}", issue)
        .replace("{title}", title)
        .replace("{initiative}", initiative)
        .replace("{actor}", actor_name)
        .replace("{rule}", rule_name)
}

fn card_of(facts: &Facts) -> Option<Card> {
    facts.issue.as_ref().map(|i| Card {
        id: i.id,
        number: i.number,
        identifier: i.identifier.clone(),
        title: i.title.clone(),
    })
}

/// `text` with the placeholders of a comment filled in for `event`; `name` is
/// what `{rule}` stands for. For workflow action blocks, which take the same.
/// `made` is the card a block made for an event that has none.
pub(crate) fn fill(
    conn: &Connection,
    text: &str,
    name: &str,
    event: &Event,
    made: Option<i64>,
) -> Result<String, StoreError> {
    let facts = facts_of(conn, event)?;
    let actor = actor_name_of(conn, event)?;
    let mut card = card_of(&facts);
    if let (None, Some(id)) = (&card, made) {
        card = conn
            .query_row(
                "SELECT i.number, p.key || '-' || i.number, i.title FROM issue i
                 JOIN project p ON p.id = i.project_id WHERE i.id = ?1",
                [id],
                |r| {
                    Ok(Card {
                        id,
                        number: r.get(0)?,
                        identifier: r.get(1)?,
                        title: r.get(2)?,
                    })
                },
            )
            .optional()?;
    }
    Ok(render(text, name, card.as_ref(), &facts, &actor))
}

/// Adds a label to a card or takes it off, keeping the others.
pub(crate) fn set_label(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    (issue_id, number): (i64, i64),
    label_id: i64,
    add: bool,
) -> Result<(), StoreError> {
    let current: Vec<i64> = {
        let mut stmt =
            tx.prepare("SELECT label_id FROM issue_label WHERE issue_id = ?1 ORDER BY label_id")?;
        stmt.query_map([issue_id], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    let mut set: BTreeSet<i64> = current.into_iter().collect();
    if add {
        set.insert(label_id);
    } else {
        set.remove(&label_id);
    }
    crate::issues::update_issue(
        tx,
        now,
        actor,
        project,
        number,
        IssuePatch {
            labels: Some(set.into_iter().collect()),
            ..IssuePatch::default()
        },
    )?;
    Ok(())
}

fn apply_all(
    tx: &Transaction<'_>,
    now: i64,
    engine: &mut Engine<'_>,
    actor: &Principal,
    rule: &Rule,
    event: &Event,
    facts: &Facts,
) -> Result<(), StoreError> {
    let key = &rule.project;
    let actor_name = actor_name_of(tx, event)?;
    let mut card = card_of(facts);
    for action in &rule.actions {
        if let Action::CreateCard {
            title,
            column_id,
            type_id,
            in_initiative,
        } = action
        {
            let initiative =
                (*in_initiative && event.entity_kind == "initiative").then_some(event.entity_id);
            let created = crate::issues::create_issue(
                tx,
                now,
                actor,
                key,
                crate::issues::NewIssue {
                    title: render(title, &rule.name, None, facts, &actor_name),
                    type_id: *type_id,
                    column_id: Some(*column_id),
                    initiative,
                    ..crate::issues::NewIssue::default()
                },
            )?;
            let issue = created.issue;
            card = Some(Card {
                id: issue.id,
                number: issue.number,
                identifier: issue.identifier,
                title: issue.title,
            });
            continue;
        }
        let Some(issue) = &card else {
            return Err(not_found("issue of the event"));
        };
        match action {
            Action::CreateCard { .. } => {}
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
                let add = matches!(action, Action::AddLabel { .. });
                let card = (issue.id, issue.number);
                set_label(tx, now, actor, key, card, *label_id, add)?;
            }
            Action::Comment { text } => {
                crate::comments::add_comment(
                    tx,
                    now,
                    actor,
                    key,
                    issue.number,
                    crate::comments::NewComment {
                        body: render(text, &rule.name, Some(issue), facts, &actor_name),
                        parent: None,
                    },
                )?;
            }
            Action::StartAgent { agent, context } => {
                let Some(agent_id) = agent_by_name(tx, agent)? else {
                    return Err(invalid(format!("{agent:?} is not a registered agent")));
                };
                let created = engine.starter.start(
                    tx,
                    now,
                    &StartAgent {
                        agent_id,
                        project: key,
                        number: issue.number,
                        trigger_event_id: event.id,
                        actor: actor.user_id,
                        context_name: context.as_deref(),
                    },
                )?;
                if !created.duplicate {
                    engine.started.push(created);
                }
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
    let depth = origin.depth + 1;
    write_firing(
        tx, now, project_id, rule, event.id, depth, outcome, reason, actions,
    )
}

/// One row of the firing log and its event.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_firing(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    rule: &Rule,
    event_id: i64,
    depth: i64,
    outcome: &str,
    reason: &str,
    actions: &[Action],
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO automation_firing (rule_id, rule_name, project_id, event_id, time, outcome,
                                        reason, actions_json, depth)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            rule.id,
            rule.name,
            project_id,
            event_id,
            now,
            outcome,
            reason,
            serde_json::to_string(actions)?,
            depth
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
            "event_id": event_id,
            "outcome": outcome,
            "reason": reason,
            "depth": depth,
        }),
    )
}
