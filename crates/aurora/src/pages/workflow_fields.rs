//! The form fields of a definition and how what they send goes back into its
//! text. Only a field whose value differs from the one shown is written, so an
//! untouched form leaves the definition as it was.

use std::collections::HashMap;

use aurora_store::automations::TRIGGERS;
use aurora_store::idea_planner;
use aurora_store::validation_policy::Trigger;
use aurora_store::workflow_checks::EVENTS;
use aurora_store::workflows::{CARD_TEAM, Problem, RIGHTS};
use serde_json::{Map, Value, json};

use super::workflow_canvas::{action_words, capital, is_block, items, text, trigger_words};
use super::workflow_ops::{BLOCK_GROUPS, BLOCK_KINDS, carry_renames, declares, default_action};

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
    /// Test definition names, ticked in a list. A name may hold a comma, so
    /// they are shown and sent as a JSON list.
    Tests,
    Ints,
    Json,
    /// Millionths of a dollar, shown and typed in dollars.
    Dollars,
    /// A user's id, or `null` for nobody, which must be written.
    Assignee,
}

pub struct Field {
    /// Keys and list positions, joined by `.`; also the form field's name.
    pub name: String,
    pub label: &'static str,
    pub kind: Kind,
    /// Shown as a list to choose from when not empty.
    pub choices: Vec<(String, String)>,
    /// Headings the choices are listed under; empty for a flat list.
    pub groups: &'static [(&'static str, &'static [&'static str])],
}

/// What the project offers for the lists.
#[derive(Default)]
pub struct Choices {
    pub agents: Vec<String>,
    pub columns: Vec<(i64, String)>,
    pub labels: Vec<(i64, String)>,
    pub types: Vec<(i64, String)>,
    pub users: Vec<(i64, String)>,
    /// Who a card can be given to.
    pub teams: Vec<(i64, String)>,
    pub webhooks: Vec<String>,
    /// The names of the project's test definitions.
    pub tests: Vec<String>,
    pub documents: Vec<(i64, String)>,
}

fn by_id(list: &[(i64, String)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(id, name)| (id.to_string(), name.clone()))
        .collect()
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
        groups: &[],
    }
}

fn chosen(mut field: Field, values: impl IntoIterator<Item = String>) -> Field {
    field.choices = values.into_iter().map(|v| (v.clone(), v)).collect();
    field
}

fn labelled(mut field: Field, choices: Vec<(String, String)>) -> Field {
    field.choices = choices;
    field
}

pub fn workflow_group(choices: &Choices) -> Group {
    use Kind::{Dollars, Int, Long, Required};
    let f = |key, label, kind| field("", key, label, kind);
    Group {
        id: "wf-limits".into(),
        title: "Name and limits".into(),
        ops: Vec::new(),
        fields: vec![
            f("name", "Name", Required),
            f("description", "Description", Long),
            f("budget.max_runs_per_day", "Runs a day", Int),
            f("budget.max_runs_per_workflow_run", "Runs for one card", Int),
            f("round_limit", "Rounds of a loop", Int),
            f("budget.max_cost_micros_per_day", "Spend a day", Dollars),
            f(
                "budget.max_cost_micros_per_workflow_run",
                "Spend for one card",
                Dollars,
            ),
            f("caps.cards_per_run", "New cards in one run", Int),
            f("caps.cards_per_day", "New cards a day", Int),
            f("caps.links_per_run", "New links in one run", Int),
            f("caps.links_per_day", "New links a day", Int),
            labelled(
                f("hold_label", "Leave cards with this label alone", Int),
                by_id(&choices.labels),
            ),
            f("burst.changes", "Changes by people", Int),
            f("burst.window_seconds", "Within this many seconds", Int),
            labelled(
                f("plan_document", "Plan document", Int),
                by_id(&choices.documents),
            ),
            labelled(
                f("plan_label", "Label for planned cards", Int),
                by_id(&choices.labels),
            ),
        ],
    }
}

pub fn node_group(i: usize, node: &Value, choices: &Choices) -> Group {
    use Kind::{Flag, Int, Ints, Long, Required, Text, Words};
    let prefix = format!("nodes.{i}.");
    let f = |key, label, kind| field(&prefix, key, label, kind);
    let mut modes = field(&prefix, "batch.mode", "Batching", Text);
    modes.choices = [
        ("none", "One run per card"),
        ("count", "After a number of cards"),
        ("window", "After a wait"),
    ]
    .map(|(v, l)| (v.to_string(), l.to_string()))
    .to_vec();
    Group {
        id: format!("wf-node-{i}"),
        title: format!("Step {}", text(node, "key")),
        ops: vec![
            (format!("node-earlier:{i}"), "Move earlier"),
            (format!("node-later:{i}"), "Move later"),
            (format!("delete-node:{i}"), "Delete step and its links"),
        ],
        fields: vec![
            f("key", "Name", Required),
            chosen(f("agent", "Team", Required), choices.agents.clone()),
            f("role", "Role", Required),
            f("message", "What to tell the agent", Long),
            f("rights", "Allowed to", Words),
            f("context", "Context", Text),
            f("create_context", "Make the context on first use", Flag),
            f("scope.projects", "Scope: project keys", Words),
            f("scope.labels", "Scope: label ids", Ints),
            f("scope.cards", "Scope: card numbers", Ints),
            modes,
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
    let words = |list: &[&str], say: fn(&str) -> &str| -> Vec<(String, String)> {
        list.iter()
            .map(|v| ((*v).to_string(), capital(say(v))))
            .collect()
    };
    let block = is_block(link);
    let kind = link["action"]["kind"].as_str().unwrap_or("");
    // A block that requires tests neither follows a block nor is followed.
    let chained = !text(link, "after").is_empty()
        || items(def, "links")
            .iter()
            .any(|l| !text(link, "key").is_empty() && text(l, "after") == text(link, "key"));
    let actions = if block {
        let mut offered = words(&BLOCK_KINDS, action_words);
        offered.retain(|(v, _)| {
            !matches!(v.as_str(), "require_tests" | "refuse_move") || !chained || kind == v
        });
        // Written through the API or MCP only; kept as it is here.
        if kind == "ask_team" {
            offered.push((kind.to_string(), action_words(kind).to_string()));
        }
        offered
    } else {
        words(
            &["start_node", "delegate", "create_card", "comment", "move"],
            action_words,
        )
    };
    let column = labelled(
        f("action.column_id", "Column (create card, move)", Int),
        by_id(&choices.columns),
    );
    let mut people = vec![("null".to_string(), "Nobody (unassign)".to_string())];
    people.extend(by_id(&choices.teams));
    let mut group = Group {
        id: format!("wf-link-{i}"),
        title: format!("Link {}", text(link, "key")),
        ops: vec![(format!("delete-link:{i}"), "Delete link")],
        fields: vec![
            chosen(f("from", "When", Text), nodes.clone()),
            labelled(f("on", "Event", Required), {
                let mut events = words(TRIGGERS, trigger_words);
                events.extend(planning_event(link, def));
                events
            }),
            f("condition", "Only if", Json),
            labelled(f("action.kind", "Then", Required), actions),
            chosen(f("to", "Step", Text), nodes),
            f("action.title", "Title of the new card", Text),
            column,
            f("action.description", "Description of the new card", Long),
            f("action.text", "Comment text", Long),
            f("settle_seconds", "Wait first", Int),
            f("round_limit", "Loop limit", Int),
            f(
                "requires_confirmation",
                "Ask a person before it starts",
                Flag,
            ),
            f("key", "Key", Required),
        ],
    };
    if block {
        for field in &mut group.fields {
            if field.name.ends_with(".action.kind") {
                field.groups = &BLOCK_GROUPS;
            }
        }
        let others: Vec<String> = items(def, "links")
            .iter()
            .filter(|l| is_block(l) && text(l, "key") != text(link, "key") && !declares(l))
            .map(|l| text(l, "key").to_string())
            .collect();
        group.title = format!("Action {}", text(link, "key"));
        group.ops = vec![(format!("delete-link:{i}"), "Delete action")];
        group.fields.extend([
            chosen(f("after", "After action", Text), others),
            labelled(
                f("action.type_id", "Type of the new card", Int),
                by_id(&choices.types),
            ),
            labelled(f("action.assignee_id", "Assign to", Kind::Assignee), people),
            labelled(f("action.label_id", "Label", Int), by_id(&choices.labels)),
            labelled(
                f("action.agent", "Team", Required),
                std::iter::once((CARD_TEAM.to_string(), "The card's team".to_string()))
                    .chain(choices.agents.iter().map(|a| (a.clone(), a.clone())))
                    .collect(),
            ),
            f("action.context", "Context", Text),
            f("action.message", "What to tell the agent", Long),
            chosen(
                f("action.webhook", "Webhook", Required),
                choices.webhooks.clone(),
            ),
            chosen(
                f("action.definition", "Test", Required),
                choices.tests.clone(),
            ),
        ]);
        let after_test = items(def, "links")
            .iter()
            .any(|l| text(l, "key") == text(link, "after") && l["action"]["kind"] == "run_test");
        if after_test || link.get("branch").is_some() {
            group.fields.push(chosen(
                f("branch", "When the test", Text),
                vec!["pass".into(), "fail".into()],
            ));
        }
    }
    // It takes an event and its action, nothing else a link can hold.
    if kind == "require_tests" {
        let own = ["key", "action.kind", "after"].map(|key| format!("{prefix}{key}"));
        group.fields.retain(|field| {
            own.contains(&field.name) && (field.name != own[2] || !text(link, "after").is_empty())
        });
        group
            .fields
            .extend(requirement_fields(&prefix, link, choices));
    }
    // An event of its own, a condition and what the refused mover is told.
    if kind == "refuse_move" {
        let own = ["key", "action.kind", "condition", "after"].map(|key| format!("{prefix}{key}"));
        group.fields.retain(|field| {
            own.contains(&field.name) && (field.name != own[3] || !text(link, "after").is_empty())
        });
        group.fields.extend([
            labelled(
                f("on", "Event", Required),
                vec![(
                    "issue.moving".to_string(),
                    capital(trigger_words("issue.moving")),
                )],
            ),
            f("action.message", "What the refused mover is told", Long),
        ]);
    }
    // A block after another has none of these, and a list would pick one.
    if !text(link, "after").is_empty() {
        let none = ["from", "on", "condition", "to"].map(|key| format!("{prefix}{key}"));
        group.fields.retain(|field| !none.contains(&field.name));
    }
    group
}

pub fn is_planning(on: &str) -> bool {
    on == idea_planner::TRIGGER || on == idea_planner::INITIATIVE_TRIGGER
}

pub fn is_planner(node: &Value) -> bool {
    node["rights"]
        .as_array()
        .is_some_and(|rights| rights.iter().any(|r| r == idea_planner::RIGHT))
}

/// The one entry for an approved idea. A link saved under either name of the
/// event keeps that name, so saving does not rewrite it.
fn planning_event(link: &Value, def: &Value) -> Option<(String, String)> {
    let on = text(link, "on");
    let value = if is_planning(on) {
        on
    } else {
        let starts = matches!(
            link["action"]["kind"].as_str(),
            None | Some("" | "start_node")
        );
        let to_planner = items(def, "nodes")
            .iter()
            .any(|n| text(n, "key") == text(link, "to") && is_planner(n));
        if !(text(link, "from").is_empty() && starts && to_planner) {
            return None;
        }
        idea_planner::INITIATIVE_TRIGGER
    };
    Some((value.to_string(), capital(trigger_words(value))))
}

/// The event and the action fields of a block that requires tests.
fn requirement_fields(prefix: &str, link: &Value, choices: &Choices) -> Vec<Field> {
    use Kind::{Flag, Int, Required, Tests, Text};
    let f = |key, label, kind| field(prefix, key, label, kind);
    let events = EVENTS
        .iter()
        .map(|(on, _)| ((*on).to_string(), capital(trigger_words(on))))
        .collect();
    let at = EVENTS.iter().find(|(on, _)| *on == text(link, "on"));
    let later: Vec<(String, String)> = [
        (Trigger::TaskCompletion, "Task completion"),
        (Trigger::InitiativeCompletion, "Initiative completion"),
    ]
    .into_iter()
    .filter(|(to, _)| at.is_some_and(|(_, from)| to > from))
    .map(|(to, label)| (to.as_str().to_string(), label.to_string()))
    .collect();
    let offered = !later.is_empty() || !link["action"]["postpone_to"].is_null();
    let mut fields = vec![
        labelled(f("on", "Event", Required), events),
        chosen(
            f("action.definitions", "Tests", Tests),
            choices.tests.clone(),
        ),
        f(
            "action.replace",
            "Replace what broader levels require",
            Flag,
        ),
    ];
    if offered {
        fields.push(labelled(
            f("action.postpone_to", "Postpone to", Text),
            later,
        ));
    }
    fields.push(f("action.area", "Area", Text));
    fields.push(f("action.issue", "Task number", Int));
    fields
}

/// Every group of the draft, the workflow's own first.
pub fn groups(def: &Value, choices: &Choices) -> Vec<Group> {
    let mut all = vec![workflow_group(choices)];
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
        "projects" | "labels" | "cards" => Some("Separated by commas; empty: no narrowing.".into()),
        "condition" => Some("{} always holds.".into()),
        "replace" => Some("With no test ticked, the event requires nothing.".into()),
        "area" => Some("A path or @name. Empty: the whole project.".into()),
        "issue" => Some("Only for this one task; not together with an area.".into()),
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
        (Kind::Assignee, Some(Value::Null)) => "null".into(),
        (_, None | Some(Value::Null)) => String::new(),
        (Kind::Dollars, Some(v)) => v.as_i64().map_or_else(|| plain(v), dollars),
        (Kind::Words | Kind::Ints, Some(Value::Array(list))) => {
            list.iter().map(plain).collect::<Vec<_>>().join(", ")
        }
        (_, Some(v)) => plain(v),
    }
}

/// Millionths of a dollar as dollars: `1.5`, `20`, `0.000001`.
fn dollars(micros: i64) -> String {
    let whole = micros / 1_000_000;
    let part = (micros % 1_000_000).abs();
    if part == 0 {
        return whole.to_string();
    }
    let sign = if micros < 0 && whole == 0 { "-" } else { "" };
    let part = format!("{part:06}");
    format!("{sign}{whole}.{}", part.trim_end_matches('0'))
}

/// Dollars as millionths, or the text itself so that the check can say it is
/// not a number.
fn micros(text: &str) -> Value {
    let text = text.trim().trim_start_matches('$').trim();
    let (whole, part) = text.split_once('.').unwrap_or((text, ""));
    let digits = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    if !digits(whole) || !(part.is_empty() || digits(part)) || part.len() > 6 {
        return Value::from(text);
    }
    let part = format!("{part:0<6}");
    match (whole.parse::<i64>(), part.parse::<i64>()) {
        (Ok(w), Ok(p)) => w
            .checked_mul(1_000_000)
            .and_then(|w| w.checked_add(p))
            .map_or_else(|| Value::from(text), Value::from),
        _ => Value::from(text),
    }
}

/// The rights of a step and the tests of a requirement, sent as one check box
/// each: `pick:F` says the boxes of the field `F` were shown, and `F:word` is a
/// ticked one. The field gets them as one list, in the order it had, so that
/// nothing changes when nothing was ticked or cleared.
pub fn gather_picks(base: &Value, sent: &mut HashMap<String, String>, choices: &Choices) {
    let shown_fields: Vec<String> = sent
        .keys()
        .filter_map(|k| k.strip_prefix("pick:").map(str::to_string))
        .collect();
    for name in shown_fields {
        let had: Vec<String> = lookup(base, &name)
            .and_then(Value::as_array)
            .map(|list| list.iter().map(plain).collect())
            .unwrap_or_default();
        let ticked = |word: &str| sent.contains_key(&format!("{name}:{word}"));
        if name.ends_with(".action.definitions") {
            let mut names: Vec<String> = had.iter().filter(|w| ticked(w)).cloned().collect();
            for test in &choices.tests {
                if ticked(test) && !names.iter().any(|w| w.eq_ignore_ascii_case(test)) {
                    names.push(test.clone());
                }
            }
            let list = if names.is_empty() {
                String::new()
            } else {
                Value::from(names).to_string()
            };
            sent.insert(name, list);
            continue;
        }
        let mut words: Vec<String> = had
            .iter()
            .filter(|w| !RIGHTS.contains(&w.as_str()) || ticked(w))
            .cloned()
            .collect();
        for right in RIGHTS {
            if ticked(right) && !words.iter().any(|w| w == right) {
                words.push((*right).to_string());
            }
        }
        sent.insert(name, words.join(", "));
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
        Kind::Assignee if sent == "null" => Value::Null,
        Kind::Assignee => number(sent),
        Kind::Dollars => micros(sent),
        Kind::Words => list().map(Value::from).collect(),
        Kind::Ints => list().map(number).collect(),
        Kind::Json | Kind::Tests => {
            serde_json::from_str(sent).unwrap_or_else(|_| Value::from(sent))
        }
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

/// Where the checks say a field is: `links.0.settle_seconds` is
/// `links[0].settle_seconds`.
pub fn path_of(name: &str) -> String {
    name.split('.').fold(String::new(), |mut path, part| {
        if part.parse::<usize>().is_ok() {
            path.push_str(&format!("[{part}]"));
        } else {
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(part);
        }
        path
    })
}

/// The number fields of `def` that hold something else, one problem for each,
/// and `def` with a stand-in number in their place. A definition with such a
/// value cannot be read at all, which would hide every other problem.
pub fn mistyped(def: &Value, choices: &Choices) -> (Value, Vec<Problem>) {
    let mut readable = def.clone();
    let mut problems = Vec::new();
    for field in groups(def, choices).iter().flat_map(|g| &g.fields) {
        let Some(value) = lookup(def, &field.name).filter(|v| !v.is_null()) else {
            continue;
        };
        let fraction =
            value.is_number() || value.as_str().is_some_and(|s| s.parse::<f64>().is_ok());
        let number = if fraction {
            "must be a whole number"
        } else {
            "must be a number"
        };
        let (stand_in, wanted) = match field.kind {
            Kind::Int | Kind::Assignee if value.as_i64().is_none() => (Value::from(1), number),
            Kind::Dollars if value.as_i64().is_none() => {
                (Value::from(1), "must be an amount in dollars, such as 1.50")
            }
            Kind::Ints => {
                let list = value.as_array();
                if list.is_some_and(|l| l.iter().all(|v| v.as_i64().is_some())) {
                    continue;
                }
                let numbers = list.into_iter().flatten().filter(|v| v.as_i64().is_some());
                (
                    numbers.cloned().collect(),
                    "must be numbers separated by commas",
                )
            }
            _ => continue,
        };
        put(&mut readable, &field.name, Some(stand_in));
        problems.push(Problem {
            path: path_of(&field.name),
            message: format!("{} {wanted}", field.label),
        });
    }
    (readable, problems)
}

/// An action takes only the keys of its kind, and no batching takes none. A
/// block after another takes no event and no condition.
fn tidy(def: &mut Value, changed: &[String], choices: &Choices) {
    for name in changed {
        if let Some(link) = name.strip_suffix(".action.kind") {
            let path = format!("{link}.action");
            let Some(action) = lookup(def, &path) else {
                continue;
            };
            let keep: &[&str] = match text(action, "kind") {
                "create_card" => &[
                    "kind",
                    "title",
                    "column_id",
                    "description",
                    "type_id",
                    "in_initiative",
                ],
                "comment" => &["kind", "text"],
                "move" => &["kind", "column_id"],
                "assign" => &["kind", "assignee_id"],
                "add_label" | "remove_label" => &["kind", "label_id"],
                "start_agent" => &["kind", "agent", "context", "message"],
                "ask_team" => &["kind", "agent", "question"],
                "send_webhook" => &["kind", "webhook"],
                "run_test" => &["kind", "definition"],
                "refuse_move" => &["kind", "message"],
                "require_tests" => &[
                    "kind",
                    "definitions",
                    "replace",
                    "postpone_to",
                    "area",
                    "issue",
                ],
                _ => &["kind"],
            };
            let mut action = action.clone();
            if let Value::Object(map) = &mut action {
                map.retain(|key, _| keep.contains(&key.as_str()));
                // Without what its kind needs, the whole definition cannot be read.
                let kind = map.get("kind").and_then(Value::as_str).unwrap_or("");
                if let Value::Object(wanted) = default_action(kind, choices) {
                    for (key, value) in wanted {
                        map.entry(key).or_insert(value);
                    }
                }
            }
            put(def, &path, Some(action));
            fit_event(def, link);
        }
        if let Some(link) = name.strip_suffix(".after") {
            let after = lookup(def, name).is_some();
            if after {
                for key in ["on", "condition", "from", "to"] {
                    put(def, &format!("{link}.{key}"), None);
                }
            } else if lookup(def, &format!("{link}.on")).is_none() {
                put(def, &format!("{link}.on"), Some("issue.moved".into()));
                fit_event(def, link);
            }
        }
        if let Some(node) = name.strip_suffix(".batch.mode") {
            let path = format!("{node}.batch");
            if lookup(def, &path).is_some_and(|b| matches!(text(b, "mode"), "" | "none")) {
                put(def, &path, Some(json!({ "mode": "none" })));
            }
        }
    }
}

/// A block that requires tests has events of its own and none of a link's
/// other settings; another action cannot stay on an event only it has.
fn fit_event(def: &mut Value, link: &str) {
    let Some(at) = lookup(def, link) else {
        return;
    };
    let on = text(at, "on");
    let its = EVENTS.iter().any(|(event, _)| *event == on);
    if at["action"]["kind"] == "require_tests" {
        if !its {
            put(
                def,
                &format!("{link}.on"),
                Some("change.revision_added".into()),
            );
        }
        for key in [
            "from",
            "to",
            "after",
            "branch",
            "condition",
            "settle_seconds",
            "round_limit",
            "requires_confirmation",
        ] {
            put(def, &format!("{link}.{key}"), None);
        }
    } else if at["action"]["kind"] == "refuse_move" {
        put(def, &format!("{link}.on"), Some("issue.moving".into()));
        for key in [
            "from",
            "to",
            "after",
            "branch",
            "settle_seconds",
            "round_limit",
            "requires_confirmation",
        ] {
            put(def, &format!("{link}.{key}"), None);
        }
    } else if (its || on == "issue.moving") && !TRIGGERS.contains(&on) {
        put(def, &format!("{link}.on"), Some("issue.moved".into()));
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
    tidy(&mut out, &changed, choices);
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

    #[test]
    fn blocks_keep_what_their_kind_holds() {
        let def = json!({ "name": "w", "links": [
            { "key": "a", "on": "issue.moved",
              "action": { "kind": "assign", "assignee_id": null } },
            { "key": "b", "after": "a",
              "action": { "kind": "start_agent", "agent": "bot", "message": "Go." } }
        ] });
        let choices = Choices {
            agents: vec!["bot".into()],
            labels: vec![(7, "bug".into())],
            users: vec![(1, "owner".into())],
            ..Choices::default()
        };
        let all: HashMap<String, String> = groups(&def, &choices)
            .iter()
            .flat_map(|g| &g.fields)
            .map(|f| (f.name.clone(), shown(&def, f)))
            .collect();
        assert_eq!(all["links.0.action.assignee_id"], "null");
        assert_eq!(apply(&def, &all, &choices), def);

        let out = apply(
            &def,
            &sent(&[("links.0.action.kind", "add_label")]),
            &choices,
        );
        assert_eq!(
            out["links"][0]["action"],
            json!({ "kind": "add_label", "label_id": 7 })
        );
        let out = apply(
            &def,
            &sent(&[("links.0.action.assignee_id", "1"), ("links.1.after", "")]),
            &choices,
        );
        assert_eq!(out["links"][0]["action"]["assignee_id"], 1);
        assert_eq!(out["links"][1]["on"], "issue.moved");
        assert_eq!(out["links"][1].get("after"), None);
        let out = apply(&out, &sent(&[("links.1.after", "a")]), &choices);
        assert_eq!(out["links"][1]["after"], "a");
        assert_eq!(out["links"][1].get("on"), None);
    }

    #[test]
    fn words_in_number_fields_are_named_and_stood_in_for() {
        let mut def = sample();
        def["links"][0]["settle_seconds"] = json!("soon");
        def["round_limit"] = json!("1.5");
        def["nodes"][0]["scope"] = json!({ "cards": [2, "x"] });
        let (readable, problems) = mistyped(&def, &Choices::default());
        assert_eq!(readable["links"][0]["settle_seconds"], 1);
        assert_eq!(readable["nodes"][0]["scope"]["cards"], json!([2]));
        let said: Vec<(&str, &str)> = problems
            .iter()
            .map(|p| (p.path.as_str(), p.message.as_str()))
            .collect();
        assert_eq!(
            said,
            [
                ("round_limit", "Rounds of a loop must be a whole number"),
                (
                    "nodes[0].scope.cards",
                    "Scope: card numbers must be numbers separated by commas"
                ),
                ("links[0].settle_seconds", "Wait first must be a number"),
            ]
        );
    }

    #[test]
    fn costs_are_typed_in_dollars() {
        for (micros, shown) in [(5_000_000, "5"), (1_500_000, "1.5"), (1, "0.000001")] {
            assert_eq!(dollars(micros), shown);
            assert_eq!(super::micros(shown), json!(micros));
        }
        assert_eq!(super::micros("$2.25"), json!(2_250_000));
        assert_eq!(super::micros("lots"), json!("lots"));
        assert_eq!(super::micros("1.1234567"), json!("1.1234567"));
    }

    #[test]
    fn ticked_rights_keep_their_order() {
        let def = json!({ "nodes": [{ "key": "a", "rights": ["comment", "read", "custom"] }] });
        let mut form = sent(&[
            ("pick:nodes.0.rights", "1"),
            ("nodes.0.rights:read", "yes"),
            ("nodes.0.rights:comment", "yes"),
        ]);
        gather_picks(&def, &mut form, &Choices::default());
        assert_eq!(form["nodes.0.rights"], "comment, read, custom");
        form.insert("nodes.0.rights:move".into(), "yes".into());
        form.remove("nodes.0.rights:read");
        gather_picks(&def, &mut form, &Choices::default());
        assert_eq!(form["nodes.0.rights"], "comment, custom, move");
    }

    #[test]
    fn a_requirement_is_filled_from_its_fields() {
        let def = json!({ "name": "w", "links": [
            { "key": "c", "on": "issue.moved", "settle_seconds": 0,
              "condition": { "field": "to_state_type", "op": "eq", "value": "completed" },
              "action": { "kind": "comment", "text": "x" } }
        ] });
        let choices = Choices {
            tests: vec!["unit".into(), "lint, fast".into()],
            ..Choices::default()
        };
        let made = apply(
            &def,
            &sent(&[("links.0.action.kind", "require_tests")]),
            &choices,
        );
        assert_eq!(
            made["links"][0],
            json!({ "key": "c", "on": "change.revision_added",
                    "action": { "kind": "require_tests", "definitions": ["unit"] } })
        );
        let all: HashMap<String, String> = groups(&made, &choices)
            .iter()
            .flat_map(|g| &g.fields)
            .map(|f| (f.name.clone(), shown(&made, f)))
            .collect();
        assert_eq!(apply(&made, &all, &choices), made);

        let mut form = sent(&[
            ("pick:links.0.action.definitions", "1"),
            ("links.0.action.definitions:lint, fast", "yes"),
            ("links.0.action.replace", "yes"),
            ("links.0.action.postpone_to", "task_completion"),
            ("links.0.action.area", "docs"),
        ]);
        gather_picks(&made, &mut form, &choices);
        let out = apply(&made, &form, &choices);
        assert_eq!(
            out["links"][0]["action"],
            json!({ "kind": "require_tests", "definitions": ["lint, fast"], "replace": true,
                    "postpone_to": "task_completion", "area": "docs" })
        );

        let mut none = sent(&[("pick:links.0.action.definitions", "1")]);
        gather_picks(&out, &mut none, &choices);
        let cleared = apply(&out, &none, &choices);
        assert_eq!(cleared["links"][0]["action"].get("definitions"), None);

        let mut run_now = made.clone();
        run_now["links"][0]["on"] = json!("validation.requested");
        let back = apply(
            &run_now,
            &sent(&[("links.0.action.kind", "comment")]),
            &choices,
        );
        assert_eq!(back["links"][0]["on"], "issue.moved");
    }
}
