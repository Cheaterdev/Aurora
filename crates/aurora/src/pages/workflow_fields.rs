//! The form fields of a definition and how what they send goes back into its
//! text. Only a field whose value differs from the one shown is written, so an
//! untouched form leaves the definition as it was.

use std::collections::HashMap;

use aurora_store::automations::TRIGGERS;
use aurora_store::workflows::RIGHTS;
use serde_json::{Map, Value, json};

use super::workflow_canvas::{items, text};
use super::workflow_ops::carry_renames;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// Kept even when empty.
    Required,
    /// An empty value removes the key, as in every kind below.
    Text,
    Long,
    Int,
    Flag,
    Words,
    Ints,
    Json,
}

pub struct Field {
    /// Keys and list positions, joined by `.`; also the form field's name.
    pub name: String,
    pub label: &'static str,
    pub kind: Kind,
    /// Shown as a list to choose from when not empty.
    pub choices: Vec<(String, String)>,
}

/// What the project offers for the lists.
#[derive(Default)]
pub struct Choices {
    pub agents: Vec<String>,
    pub columns: Vec<(i64, String)>,
}

pub struct Group {
    pub id: String,
    pub title: String,
    pub fields: Vec<Field>,
    /// The buttons of the group: what each asks for and its label.
    pub ops: Vec<(String, &'static str)>,
}

fn field(prefix: &str, key: &str, label: &'static str, kind: Kind) -> Field {
    Field {
        name: format!("{prefix}{key}"),
        label,
        kind,
        choices: Vec::new(),
    }
}

fn chosen(mut field: Field, values: impl IntoIterator<Item = String>) -> Field {
    field.choices = values.into_iter().map(|v| (v.clone(), v)).collect();
    field
}

pub fn workflow_group() -> Group {
    use Kind::{Int, Long, Required};
    let f = |key, label, kind| field("", key, label, kind);
    Group {
        id: "wf-limits".into(),
        title: "Name and limits".into(),
        ops: Vec::new(),
        fields: vec![
            f("name", "Name", Required),
            f("description", "Description", Long),
            f("round_limit", "Round limit of every loop", Int),
            f("budget.max_runs_per_day", "Most runs per day", Int),
            f(
                "budget.max_cost_micros_per_day",
                "Most cost per day (millionths of a dollar)",
                Int,
            ),
            f(
                "budget.max_runs_per_workflow_run",
                "Most runs per workflow run",
                Int,
            ),
            f(
                "budget.max_cost_micros_per_workflow_run",
                "Most cost per workflow run (millionths of a dollar)",
                Int,
            ),
            f("caps.cards_per_run", "Most cards created per run", Int),
            f("caps.cards_per_day", "Most cards created per day", Int),
            f("caps.links_per_run", "Most links created per run", Int),
            f("caps.links_per_day", "Most links created per day", Int),
            f("hold_label", "Hold label (label id)", Int),
            f(
                "burst.changes",
                "Pause after this many changes by people",
                Int,
            ),
            f("burst.window_seconds", "Within this many seconds", Int),
            f("plan_document", "Plan document (id)", Int),
            f("plan_label", "Plan label (label id)", Int),
        ],
    }
}

pub fn node_group(i: usize, node: &Value, choices: &Choices) -> Group {
    use Kind::{Flag, Int, Ints, Long, Required, Text, Words};
    let prefix = format!("nodes.{i}.");
    let f = |key, label, kind| field(&prefix, key, label, kind);
    let modes = ["none", "count", "window"].map(String::from);
    Group {
        id: format!("wf-node-{i}"),
        title: format!("Node {}", text(node, "key")),
        ops: vec![
            (format!("node-earlier:{i}"), "Move earlier"),
            (format!("node-later:{i}"), "Move later"),
            (format!("delete-node:{i}"), "Delete node and its links"),
        ],
        fields: vec![
            f("key", "Key", Required),
            f("role", "Role", Required),
            chosen(f("agent", "Agent", Required), choices.agents.clone()),
            f("context", "Context", Text),
            f("create_context", "Make the context on first use", Flag),
            f("message", "First message", Long),
            f("rights", "Rights", Words),
            f("scope.projects", "Scope: project keys", Words),
            f("scope.labels", "Scope: label ids", Ints),
            f("scope.cards", "Scope: card numbers", Ints),
            chosen(f("batch.mode", "Batching", Text), modes),
            f("batch.count", "Batch: items that start it", Int),
            f("batch.window_seconds", "Batch: seconds to wait", Int),
            f("batch.cap", "Batch: most items", Int),
            f("batch.failed_link", "Batch: link for failed items", Text),
            f("validator", "Checks the plan", Flag),
        ],
    }
}

pub fn link_group(i: usize, link: &Value, def: &Value, choices: &Choices) -> Group {
    use Kind::{Flag, Int, Json, Long, Required, Text};
    let prefix = format!("links.{i}.");
    let f = |key, label, kind| field(&prefix, key, label, kind);
    let nodes: Vec<String> = items(def, "nodes")
        .iter()
        .map(|n| text(n, "key").to_string())
        .collect();
    let actions = ["start_node", "delegate", "create_card", "comment", "move"].map(String::from);
    let mut column = f("action.column_id", "Column (create card, move)", Int);
    column.choices = choices
        .columns
        .iter()
        .map(|(id, name)| (id.to_string(), name.clone()))
        .collect();
    Group {
        id: format!("wf-link-{i}"),
        title: format!("Link {}", text(link, "key")),
        ops: vec![(format!("delete-link:{i}"), "Delete link")],
        fields: vec![
            f("key", "Key", Required),
            chosen(f("from", "From node", Text), nodes.clone()),
            chosen(
                f("on", "Event", Required),
                TRIGGERS.iter().map(|t| (*t).to_string()),
            ),
            f("condition", "Condition (JSON)", Json),
            chosen(f("action.kind", "Action", Required), actions),
            chosen(f("to", "To node", Text), nodes),
            f("action.title", "Title of the new card", Text),
            column,
            f("action.description", "Description of the new card", Long),
            f("action.text", "Comment text", Long),
            f("requires_confirmation", "Wait for a person", Flag),
            f("round_limit", "Round limit", Int),
            f("settle_seconds", "Settle time (seconds)", Int),
        ],
    }
}

/// Every group of the draft, the workflow's own first.
pub fn groups(def: &Value, choices: &Choices) -> Vec<Group> {
    let mut all = vec![workflow_group()];
    for (i, node) in items(def, "nodes").iter().enumerate() {
        all.push(node_group(i, node, choices));
    }
    for (i, link) in items(def, "links").iter().enumerate() {
        all.push(link_group(i, link, def, choices));
    }
    all
}

pub fn hint(name: &str) -> Option<String> {
    let key = name.rsplit('.').next().unwrap_or(name);
    match key {
        "rights" => Some(format!("Separated by commas: {}.", RIGHTS.join(", "))),
        "projects" | "labels" | "cards" => Some("Separated by commas; empty: no narrowing.".into()),
        "condition" => Some("{} always holds.".into()),
        _ => None,
    }
}

fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |v, part| match v {
        Value::Array(list) => list.get(part.parse::<usize>().ok()?),
        other => other.get(part),
    })
}

fn plain(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

/// What the form shows for a field.
pub fn shown(def: &Value, field: &Field) -> String {
    let value = lookup(def, &field.name);
    match (field.kind, value) {
        (Kind::Flag, v) => if v == Some(&Value::Bool(true)) {
            "yes"
        } else {
            "no"
        }
        .into(),
        (_, None | Some(Value::Null)) => String::new(),
        (Kind::Words | Kind::Ints, Some(Value::Array(list))) => {
            list.iter().map(plain).collect::<Vec<_>>().join(", ")
        }
        (Kind::Json, Some(v)) => plain(v),
        (_, Some(v)) => plain(v),
    }
}

/// A number, or the text itself so that the check can say it is not one.
fn number(text: &str) -> Value {
    text.trim()
        .parse::<i64>()
        .map_or_else(|_| Value::from(text), Value::from)
}

fn parsed(kind: Kind, sent: &str) -> Option<Value> {
    if kind == Kind::Flag {
        return Some(Value::Bool(sent == "yes"));
    }
    if sent.trim().is_empty() {
        return (kind == Kind::Required).then(|| Value::from(""));
    }
    let list = || sent.split(',').map(str::trim).filter(|w| !w.is_empty());
    Some(match kind {
        Kind::Int => number(sent),
        Kind::Words => list().map(Value::from).collect(),
        Kind::Ints => list().map(number).collect(),
        Kind::Json => serde_json::from_str(sent).unwrap_or_else(|_| Value::from(sent)),
        _ => Value::from(sent),
    })
}

fn put(target: &mut Value, path: &str, new: Option<Value>) {
    let (head, rest) = match path.split_once('.') {
        Some((head, rest)) => (head, Some(rest)),
        None => (path, None),
    };
    if let Value::Array(list) = target {
        if let (Some(item), Some(rest)) = (
            head.parse::<usize>().ok().and_then(|i| list.get_mut(i)),
            rest,
        ) {
            put(item, rest, new);
        }
        return;
    }
    let Value::Object(map) = target else {
        return;
    };
    match (rest, new) {
        (None, Some(new)) => {
            map.insert(head.to_string(), new);
        }
        (None, None) => {
            map.remove(head);
        }
        (Some(rest), new) => {
            if new.is_some() && !map.contains_key(head) {
                map.insert(head.to_string(), Value::Object(Map::new()));
            }
            if let Some(inner) = map.get_mut(head) {
                put(inner, rest, new);
            }
        }
    }
}

/// An action takes only the keys of its kind, and no batching takes none.
fn tidy(def: &mut Value, changed: &[String]) {
    for name in changed {
        if let Some(link) = name.strip_suffix(".action.kind") {
            let path = format!("{link}.action");
            let Some(action) = lookup(def, &path) else {
                continue;
            };
            let keep: &[&str] = match text(action, "kind") {
                "create_card" => &["kind", "title", "column_id", "description"],
                "comment" => &["kind", "text"],
                "move" => &["kind", "column_id"],
                _ => &["kind"],
            };
            let mut action = action.clone();
            if let Value::Object(map) = &mut action {
                map.retain(|key, _| keep.contains(&key.as_str()));
            }
            put(def, &path, Some(action));
        }
        if let Some(node) = name.strip_suffix(".batch.mode") {
            let path = format!("{node}.batch");
            if lookup(def, &path).is_some_and(|b| matches!(text(b, "mode"), "" | "none")) {
                put(def, &path, Some(json!({ "mode": "none" })));
            }
        }
    }
}

/// `base` with every field the person changed.
pub fn apply(base: &Value, sent: &HashMap<String, String>, choices: &Choices) -> Value {
    let mut out = base.clone();
    let mut changed = Vec::new();
    for field in groups(base, choices).iter().flat_map(|g| &g.fields) {
        let Some(value) = sent.get(&field.name) else {
            continue;
        };
        let value = value.replace("\r\n", "\n");
        if value != shown(base, field).replace("\r\n", "\n") {
            put(&mut out, &field.name, parsed(field.kind, &value));
            changed.push(field.name.clone());
        }
    }
    carry_renames(base, &mut out);
    tidy(&mut out, &changed);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn sample() -> Value {
        json!({
            "name": "build",
            "budget": { "max_runs_per_day": 5 },
            "nodes": [{ "key": "a", "role": "A", "agent": "bot", "rights": ["read"] }],
            "links": [{ "key": "l", "on": "issue.created",
                        "action": { "kind": "comment", "text": "hi" }, "to": "a" }]
        })
    }

    #[test]
    fn an_untouched_form_changes_nothing() {
        let def = sample();
        let choices = Choices::default();
        let all: HashMap<String, String> = groups(&def, &choices)
            .iter()
            .flat_map(|g| &g.fields)
            .map(|f| (f.name.clone(), shown(&def, f)))
            .collect();
        assert_eq!(apply(&def, &all, &choices), def);
    }

    #[test]
    fn changed_fields_are_written_with_their_types() {
        let out = apply(
            &sample(),
            &sent(&[
                ("budget.max_runs_per_day", ""),
                ("round_limit", "3"),
                ("nodes.0.rights", "read, comment"),
                ("nodes.0.scope.cards", "1, x"),
                ("links.0.action.kind", "start_node"),
                ("links.0.requires_confirmation", "yes"),
            ]),
            &Choices::default(),
        );
        assert_eq!(out["round_limit"], 3);
        assert_eq!(out["budget"], json!({}));
        assert_eq!(out["nodes"][0]["rights"], json!(["read", "comment"]));
        assert_eq!(out["nodes"][0]["scope"]["cards"], json!([1, "x"]));
        assert_eq!(out["links"][0]["action"], json!({ "kind": "start_node" }));
        assert_eq!(out["links"][0]["requires_confirmation"], true);
    }
}
