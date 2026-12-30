//! A link's condition as form lines: "all" or "any" of a list, each line
//! optionally negated. Anything else has no form and is edited as text.
//!
//! The lines are turned back into the condition's text before the other fields
//! are read, so an untouched form leaves the condition exactly as it was.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::workflow_canvas::items;
use super::workflow_fields::Choices;

/// The most entries the grammar allows in one list.
pub const MAX_LINES: usize = 10;

/// What a field list offers for a payload field; its name is typed beside it.
pub const PAYLOAD: &str = "payload.";

const ENDING: &str = "run_outcome";

pub const FIELDS: [(&str, &str); 18] = [
    ("run_outcome", "Run outcome"),
    ("run_agent", "Run's agent"),
    ("run_agent_id", "Run's agent id"),
    ("to_state_type", "Moved to state"),
    ("from_state_type", "Moved from state"),
    ("to_column_id", "Moved to column"),
    ("from_column_id", "Moved from column"),
    ("state_type", "State"),
    ("column_id", "Column"),
    ("labels", "Labels"),
    ("type_id", "Type"),
    ("priority", "Priority"),
    ("assignee_id", "Team"),
    ("actor_id", "Who caused it"),
    ("title", "Title"),
    ("in_open_cycle", "In the open cycle"),
    ("whole_card", "Top card with subtasks"),
    (PAYLOAD, "Field of the event\u{2026}"),
];

pub const OPS: [(&str, &str); 4] = [
    ("eq", "is"),
    ("ne", "is not"),
    ("in", "is one of"),
    ("contains", "contains"),
];

/// One line as the form shows and sends it.
#[derive(Clone, PartialEq, Default)]
pub struct Line {
    pub not: bool,
    /// A name of [`FIELDS`]; [`PAYLOAD`] takes `name`.
    pub field: String,
    pub name: String,
    pub op: String,
    pub value: String,
}

pub struct Form {
    /// `all` or `any`.
    pub mode: &'static str,
    pub lines: Vec<Line>,
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::Null => Some("null".into()),
        // A text input cannot hold a line break.
        Value::String(s) if !s.contains(['\n', '\r']) => Some(s.clone()),
        Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        _ => None,
    }
}

fn leaf(value: &Value) -> Option<Line> {
    let map = value.as_object().filter(|map| map.len() == 3)?;
    let field = map.get("field")?.as_str()?;
    let op = map.get("op")?.as_str()?;
    if !OPS.iter().any(|(known, _)| *known == op) {
        return None;
    }
    let value = match map.get("value")? {
        Value::Array(list) if op == "in" => {
            let words: Vec<String> = list.iter().map(scalar).collect::<Option<_>>()?;
            // Joined by commas, these would be read back as other entries.
            if words
                .iter()
                .any(|w| w.is_empty() || w.contains(',') || w.trim() != w)
            {
                return None;
            }
            words.join(", ")
        }
        other if op != "in" => scalar(other)?,
        _ => return None,
    };
    let (field, name) = match field.strip_prefix(PAYLOAD) {
        Some(name) => (PAYLOAD.to_string(), name.to_string()),
        None => (field.to_string(), String::new()),
    };
    Some(Line {
        not: false,
        field,
        name,
        op: op.to_string(),
        value,
    })
}

fn line(value: &Value) -> Option<Line> {
    match value.as_object() {
        Some(map) if map.len() == 1 && map.contains_key("not") => {
            leaf(&map["not"]).map(|line| Line { not: true, ..line })
        }
        _ => leaf(value),
    }
}

/// The form of `condition`; `None` when it can only be edited as text.
pub fn form(condition: Option<&Value>) -> Option<Form> {
    let empty = Form {
        mode: "all",
        lines: Vec::new(),
    };
    let value = match condition {
        None | Some(Value::Null) => return Some(empty),
        Some(Value::Object(map)) if map.is_empty() => return Some(empty),
        Some(value) => value,
    };
    for mode in ["all", "any"] {
        if let Some(list) = value.get(mode) {
            let list = list.as_array().filter(|list| {
                value.as_object().is_some_and(|map| map.len() == 1)
                    && (1..=MAX_LINES).contains(&list.len())
            })?;
            let lines = list.iter().map(line).collect::<Option<_>>()?;
            return Some(Form { mode, lines });
        }
    }
    Some(Form {
        mode: "all",
        lines: vec![line(value)?],
    })
}

/// How the run must end, when the choice of success, failed or either (empty)
/// can say it: the place of its line, if any, and the choice.
pub fn ending(form: &Form) -> Option<(Option<usize>, &'static str)> {
    if form.mode == "any" && !form.lines.is_empty() {
        return None;
    }
    let mut own = (0..).zip(&form.lines).filter(|l| l.1.field == ENDING);
    let Some((place, line)) = own.next() else {
        return Some((None, ""));
    };
    if own.next().is_some() || line.not || line.op != "eq" {
        return None;
    }
    match line.value.as_str() {
        "success" | "succeeded" => Some((Some(place), "success")),
        "failed" => Some((Some(place), "failed")),
        _ => None,
    }
}

/// The values a field is picked from; empty when it is typed.
pub fn values(field: &str, choices: &Choices) -> Vec<(String, String)> {
    let words = |list: &[&str]| -> Vec<(String, String)> {
        list.iter()
            .map(|w| ((*w).to_string(), w.replace('_', " ")))
            .collect()
    };
    let by_id = |list: &[(i64, String)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(id, name)| (id.to_string(), name.clone()))
            .collect()
    };
    match field {
        "run_outcome" => words(&[
            "success",
            "failed",
            "interrupted",
            "canceled",
            "stopped_by_budget",
            "needs_person",
            "limit_reached",
        ]),
        "state_type" | "from_state_type" | "to_state_type" => words(&[
            "idea",
            "proposal",
            "backlog",
            "unstarted",
            "started",
            "completed",
            "canceled",
        ]),
        "priority" => {
            let mut all = words(&["urgent", "high", "medium", "low"]);
            all.push(("null".into(), "none".into()));
            all
        }
        "in_open_cycle" | "whole_card" => {
            vec![("true".into(), "yes".into()), ("false".into(), "no".into())]
        }
        "column_id" | "from_column_id" | "to_column_id" => by_id(&choices.columns),
        "labels" => by_id(&choices.labels),
        "type_id" => by_id(&choices.types),
        "assignee_id" => {
            let mut all = vec![("null".to_string(), "Nobody".to_string())];
            all.extend(by_id(&choices.teams));
            all
        }
        "actor_id" => by_id(&choices.users),
        "run_agent" => choices
            .agents
            .iter()
            .map(|a| (a.clone(), a.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// What the text of a value stands for in `field`.
fn typed(field: &str, text: &str) -> Value {
    match field {
        "column_id" | "from_column_id" | "to_column_id" | "type_id" | "assignee_id"
        | "actor_id" | "run_agent_id" | "labels" => match text.trim() {
            "null" => Value::Null,
            word => word
                .parse::<i64>()
                .map_or_else(|_| Value::from(text), Value::from),
        },
        "priority" if text == "null" => Value::Null,
        "in_open_cycle" | "whole_card" => text
            .trim()
            .parse::<bool>()
            .map_or_else(|_| Value::from(text), Value::from),
        PAYLOAD => match serde_json::from_str::<Value>(text) {
            Ok(v @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_))) => v,
            _ => Value::from(text),
        },
        _ => Value::from(text),
    }
}

fn built(line: &Line) -> Value {
    let field = if line.field == PAYLOAD {
        format!("{PAYLOAD}{}", line.name.trim())
    } else {
        line.field.clone()
    };
    let value = if line.op == "in" {
        line.value
            .split(',')
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .map(|w| typed(&line.field, w))
            .collect()
    } else {
        typed(&line.field, &line.value)
    };
    let leaf = json!({ "field": field, "op": line.op, "value": value });
    if line.not {
        json!({ "not": leaf })
    } else {
        leaf
    }
}

/// Makes the operator and value of a line fit a field picked just now.
fn refit(line: &mut Line, before: &str, choices: &Choices) {
    if line.field == "labels" && line.op == "eq" {
        line.op = "contains".into();
    } else if before == "labels"
        && line.op == "contains"
        && !matches!(line.field.as_str(), "title" | PAYLOAD)
    {
        line.op = "eq".into();
    }
    let offered = values(&line.field, choices);
    if let Some((first, _)) = offered.first() {
        if !offered.iter().any(|(value, _)| *value == line.value) {
            line.value = first.clone();
        }
    } else if !values(before, choices).is_empty() {
        line.value = String::new();
    }
}

/// The condition the lines sent for `name` stand for; `None` for no condition.
fn read(
    stored: Option<&Value>,
    was: &Form,
    name: &str,
    count: usize,
    sent: &HashMap<String, String>,
    choices: &Choices,
) -> Option<Value> {
    let get = |part: String| sent.get(&format!("{name}:{part}")).cloned();
    let mode = match get("mode".into()).as_deref() {
        Some("any") => "any",
        _ => "all",
    };
    // Each line, with the stored part it came from when nothing in it changed.
    let mut lines: Vec<(Line, Option<usize>)> = Vec::new();
    for n in 0..count.min(MAX_LINES) {
        let old = was.lines.get(n);
        let Some(field) = get(format!("{n}:field")) else {
            if let Some(old) = old {
                lines.push((old.clone(), Some(n)));
            }
            continue;
        };
        if field.is_empty() {
            continue;
        }
        let mut now = Line {
            not: get(format!("{n}:not")).is_some(),
            field,
            name: get(format!("{n}:name")).unwrap_or_default(),
            op: get(format!("{n}:op")).unwrap_or_else(|| "eq".into()),
            value: get(format!("{n}:value")).unwrap_or_default(),
        };
        let same = old == Some(&now);
        if let Some(old) = old
            && old.field != now.field
        {
            refit(&mut now, &old.field, choices);
        }
        lines.push((now, same.then_some(n)));
    }
    // Its line is not among those sent, so it is still here as it was.
    if let Some(want) = get("ending".into())
        && let Some((place, had)) = ending(was)
        && want != had
    {
        lines.retain(|(_, kept)| place.is_none() || *kept != place);
        if matches!(want.as_str(), "success" | "failed") {
            let line = Line {
                field: ENDING.into(),
                op: "eq".into(),
                value: want,
                ..Line::default()
            };
            lines.insert(0, (line, None));
        }
    }
    if let Some(field) = get("new".into()).filter(|f| !f.is_empty())
        && lines.len() < MAX_LINES
    {
        let mut new = Line {
            field,
            op: "eq".into(),
            ..Line::default()
        };
        refit(&mut new, "", choices);
        lines.push((new, None));
    }
    let untouched = mode == was.mode
        && lines.len() == was.lines.len()
        && lines.iter().enumerate().all(|(n, l)| l.1 == Some(n));
    if untouched {
        return stored.cloned();
    }
    let listed = stored.is_some_and(|s| s.get("all").is_some() || s.get("any").is_some());
    let mut parts: Vec<Value> = lines
        .iter()
        .map(|(line, kept)| {
            let old = kept.and_then(|n| match stored?.get(was.mode) {
                Some(list) => list.get(n),
                None => stored,
            });
            old.cloned().unwrap_or_else(|| built(line))
        })
        .collect();
    match parts.len() {
        0 => None,
        1 if mode == "all" && !listed => parts.pop(),
        _ => {
            let mut map = Map::new();
            map.insert(mode.to_string(), Value::Array(parts));
            Some(Value::Object(map))
        }
    }
}

/// Puts the condition of every link shown as lines (`cond:F` says how many the
/// field `F` had) into `sent` as its text.
pub fn gather(base: &Value, sent: &mut HashMap<String, String>, choices: &Choices) {
    for (i, link) in items(base, "links").iter().enumerate() {
        let name = format!("links.{i}.condition");
        let Some(count) = sent
            .get(&format!("cond:{name}"))
            .and_then(|n| n.parse::<usize>().ok())
        else {
            continue;
        };
        let stored = link.get("condition");
        let Some(was) = form(stored) else {
            continue;
        };
        let now = read(stored, &was, &name, count, sent, choices);
        // As `shown` writes it, so that an unchanged condition reads as such.
        let text = match now {
            None | Some(Value::Null) => String::new(),
            Some(value) => value.to_string(),
        };
        sent.insert(name, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Choices {
        Choices {
            columns: vec![(4, "Done".into()), (5, "Todo".into())],
            labels: vec![(7, "bug".into())],
            ..Choices::default()
        }
    }

    /// The form of `stored` sent back with `changes` over it.
    fn edited(stored: &Value, changes: &[(&str, &str)]) -> Value {
        let base = json!({ "links": [{ "condition": stored }] });
        let shown = form(Some(stored)).expect("a form");
        let at = "links.0.condition";
        let mut sent = HashMap::from([
            (format!("cond:{at}"), shown.lines.len().to_string()),
            (format!("{at}:mode"), shown.mode.to_string()),
        ]);
        for (n, line) in shown.lines.iter().enumerate() {
            for (part, value) in [
                ("field", &line.field),
                ("name", &line.name),
                ("op", &line.op),
                ("value", &line.value),
            ] {
                sent.insert(format!("{at}:{n}:{part}"), value.clone());
            }
            if line.not {
                sent.insert(format!("{at}:{n}:not"), "yes".into());
            }
        }
        for (part, value) in changes {
            sent.insert(format!("{at}:{part}"), (*value).to_string());
        }
        gather(&base, &mut sent, &choices());
        serde_json::from_str(&sent[at]).unwrap_or(Value::Null)
    }

    fn is(field: &str, value: Value) -> Value {
        json!({ "field": field, "op": "eq", "value": value })
    }

    #[test]
    fn an_untouched_form_keeps_the_condition_as_it_was() {
        for stored in [
            json!({}),
            is("run_outcome", json!("succeeded")),
            json!({ "not": is("assignee_id", Value::Null) }),
            json!({ "any": [is("payload.a.b", json!("5")), is("title", json!("null"))] }),
            json!({ "all": [{ "field": "labels", "op": "in", "value": [7, "x"] }] }),
        ] {
            let got = edited(&stored, &[]);
            assert_eq!(got, stored);
        }
    }

    #[test]
    fn how_the_run_ends_is_one_choice() {
        let typed = is("type_id", json!(3));
        let failed = is("run_outcome", json!("failed"));
        let won = is("run_outcome", json!("success"));
        // Its own line is not sent; the choice stands for it.
        let pick = |stored: &Value, hidden: Option<usize>, want: &str| {
            let base = json!({ "links": [{ "condition": stored }] });
            let shown = form(Some(stored)).expect("a form");
            let at = "links.0.condition";
            let mut sent = HashMap::from([
                (format!("cond:{at}"), shown.lines.len().to_string()),
                (format!("{at}:mode"), shown.mode.to_string()),
                (format!("{at}:ending"), want.to_string()),
            ]);
            for (n, line) in shown.lines.iter().enumerate() {
                if Some(n) != hidden {
                    sent.insert(format!("{at}:{n}:field"), line.field.clone());
                    sent.insert(format!("{at}:{n}:op"), line.op.clone());
                    sent.insert(format!("{at}:{n}:value"), line.value.clone());
                }
            }
            gather(&base, &mut sent, &choices());
            serde_json::from_str(&sent[at]).unwrap_or(Value::Null)
        };
        assert_eq!(pick(&json!({}), None, "failed"), failed);
        assert_eq!(pick(&failed, Some(0), "failed"), failed);
        assert_eq!(pick(&failed, Some(0), "success"), won);
        assert_eq!(pick(&failed, Some(0), ""), Value::Null);
        assert_eq!(pick(&typed, None, ""), typed);
        assert_eq!(
            pick(&typed, None, "success"),
            json!({ "all": [won, typed] })
        );
        let both = json!({ "all": [typed, failed] });
        assert_eq!(pick(&both, Some(1), ""), json!({ "all": [typed] }));

        for unusual in [
            json!({ "any": [failed, typed] }),
            json!({ "not": failed }),
            json!({ "all": [failed, won] }),
            is("run_outcome", json!("canceled")),
        ] {
            assert_eq!(ending(&form(Some(&unusual)).expect("a form")), None);
        }
    }

    #[test]
    fn deeper_or_unusual_conditions_have_no_form() {
        let leaf = is("title", json!("a"));
        for stored in [
            json!({ "all": [{ "any": [leaf] }] }),
            json!({ "not": { "not": leaf } }),
            json!({ "not": { "all": [leaf] } }),
            json!({ "all": [] }),
            json!({ "field": "title", "op": "like", "value": "a" }),
            json!({ "field": "title", "op": "in", "value": ["a,b"] }),
            json!({ "field": "title", "op": "eq", "value": "a\nb" }),
        ] {
            assert!(form(Some(&stored)).is_none(), "{stored}");
        }
    }

    #[test]
    fn lines_are_added_negated_joined_and_removed() {
        let one = edited(&json!({}), &[("new", "to_column_id")]);
        assert_eq!(one, is("to_column_id", json!(4)));
        let two = edited(&one, &[("new", "labels")]);
        let labelled = json!({ "field": "labels", "op": "contains", "value": 7 });
        assert_eq!(two, json!({ "all": [one, labelled] }));
        let any = edited(&two, &[("mode", "any"), ("1:not", "yes")]);
        assert_eq!(any, json!({ "any": [one, { "not": labelled }] }));
        let left = edited(&any, &[("0:field", "")]);
        assert_eq!(left, json!({ "any": [{ "not": labelled }] }));
        assert_eq!(edited(&left, &[("0:field", "")]), Value::Null);
    }

    #[test]
    fn values_take_the_type_of_their_field() {
        let stored = is("title", json!("7"));
        let got = edited(&stored, &[("0:field", "priority")]);
        assert_eq!(got, is("priority", json!("urgent")));
        let got = edited(&got, &[("0:value", "null")]);
        assert_eq!(got, is("priority", Value::Null));
        let got = edited(&stored, &[("0:field", PAYLOAD), ("0:name", "count")]);
        assert_eq!(got, is("payload.count", json!(7)));
        let got = edited(&got, &[("0:op", "in"), ("0:value", "1, \"2\", a")]);
        assert_eq!(got["value"], json!([1, "2", "a"]));
    }
}
