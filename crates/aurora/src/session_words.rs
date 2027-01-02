//! Plain words for the session view: what a tool call or result says, without
//! a brace or a quote of JSON.
//!
//! The input of a call and the data of a result are untrusted. Nothing here
//! returns JSON text: structured data becomes a list of key and value pairs of
//! its top-level fields, a table for a list of records, and nested data is
//! summarized ("3 items", "4 fields"). The strings are plain text; the page
//! puts them in with `textContent`.

use serde::Serialize;
use serde_json::{Map, Value};

/// A longer value is cut here; the page offers "Show all" for what is kept.
const MAX_VALUE_CHARS: usize = 4000;
const MAX_FIELDS: usize = 40;
const MAX_ROWS: usize = 25;
const MAX_COLUMNS: usize = 6;
const MAX_CELL_CHARS: usize = 120;
const MAX_NAME_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Field {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Records left out of `rows`.
    pub more: usize,
}

/// What a result's structured data comes to: its fields, or a table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Data {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<Field>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<Table>,
}

impl Data {
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.table.is_none()
    }
}

fn cut(text: &str, most: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(most).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// `due_date` reads "Due date", `blockedBy` reads "Blocked by".
pub fn label(key: &str) -> String {
    let mut out = String::new();
    let mut previous_lower = false;
    for c in cut(key, MAX_NAME_CHARS).chars() {
        if c == '_' || c == '-' {
            out.push(' ');
            previous_lower = false;
        } else if c.is_uppercase() && previous_lower {
            out.push(' ');
            out.extend(c.to_lowercase());
            previous_lower = false;
        } else {
            out.push(c);
            previous_lower = c.is_lowercase() || c.is_ascii_digit();
        }
    }
    let mut chars = out.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// One value as a short plain phrase; nested data is only counted.
pub fn scalar(value: &Value, limit: usize) -> String {
    match value {
        Value::Null => "none".to_string(),
        Value::Bool(true) => "yes".to_string(),
        Value::Bool(false) => "no".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(text) => cut(text, limit),
        Value::Array(items) => {
            if items.is_empty() {
                "none".to_string()
            } else if items.iter().all(|i| !i.is_array() && !i.is_object()) && items.len() <= 6 {
                let joined = items
                    .iter()
                    .map(|i| scalar(i, 40))
                    .collect::<Vec<_>>()
                    .join(", ");
                cut(&joined, limit)
            } else {
                count(items.len(), "item", "items")
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                "none".to_string()
            } else {
                count(map.len(), "field", "fields")
            }
        }
    }
}

/// The top-level fields of an object, in the order given.
pub fn fields(map: &Map<String, Value>) -> Vec<Field> {
    map.iter()
        .take(MAX_FIELDS)
        .map(|(key, value)| Field {
            key: label(key),
            value: scalar(value, MAX_VALUE_CHARS),
        })
        .collect()
}

fn is_flat_record(value: &Value) -> bool {
    value.as_object().is_some_and(|m| !m.is_empty())
}

/// Fields for an object, a table for a list of records, a field list of
/// positions for any other list, one field for a lone value.
pub fn data(value: &Value) -> Data {
    match value {
        Value::Object(map) => {
            // A wrapper such as {"ok":true,"data":{...}} shows what it wraps.
            if let Some(inner) = map
                .get("data")
                .filter(|inner| inner.is_object() || inner.is_array())
                && map
                    .keys()
                    .all(|k| matches!(k.as_str(), "ok" | "status" | "data"))
            {
                return data(inner);
            }
            let mut out = Data::default();
            let mut plain = Map::new();
            for (key, value) in map {
                match value {
                    Value::Array(items)
                        if items.len() > 1
                            && items.iter().all(is_flat_record)
                            && out.table.is_none()
                            && map.len() <= 3 =>
                    {
                        out.table = Some(table(items));
                    }
                    _ => {
                        plain.insert(key.clone(), value.clone());
                    }
                }
            }
            out.fields = fields(&plain);
            out
        }
        Value::Array(items) if items.iter().all(is_flat_record) && !items.is_empty() => Data {
            fields: Vec::new(),
            table: Some(table(items)),
        },
        Value::Array(items) => Data {
            fields: items
                .iter()
                .take(MAX_FIELDS)
                .enumerate()
                .map(|(i, v)| Field {
                    key: (i + 1).to_string(),
                    value: scalar(v, MAX_VALUE_CHARS),
                })
                .collect(),
            table: None,
        },
        other => Data {
            fields: vec![Field {
                key: "Value".to_string(),
                value: scalar(other, MAX_VALUE_CHARS),
            }],
            table: None,
        },
    }
}

fn table(items: &[Value]) -> Table {
    // The columns are the first record's keys whose values are short.
    let mut columns: Vec<String> = Vec::new();
    for item in items.iter().take(5) {
        let Some(map) = item.as_object() else {
            continue;
        };
        for (key, value) in map {
            let short = !matches!(value, Value::Array(_) | Value::Object(_))
                && scalar(value, 200).chars().count() <= 60;
            if short && !columns.contains(key) && columns.len() < MAX_COLUMNS {
                columns.push(key.clone());
            }
        }
    }
    let rows = items
        .iter()
        .take(MAX_ROWS)
        .map(|item| {
            columns
                .iter()
                .map(|c| {
                    item.get(c)
                        .map_or_else(String::new, |v| scalar(v, MAX_CELL_CHARS))
                })
                .collect()
        })
        .collect();
    Table {
        columns: columns.iter().map(|c| label(c)).collect(),
        rows,
        more: items.len().saturating_sub(MAX_ROWS),
    }
}

/// Text that is a whole JSON object or list, parsed; `None` for anything else.
pub fn structured(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    serde_json::from_str::<Value>(trimmed)
        .ok()
        .filter(|v| v.is_object() || v.is_array())
}

fn text<'a>(input: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|n| input.get(*n).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

fn issue_of(input: &Value) -> Option<String> {
    if let Some(issue) = text(input, &["issue"]) {
        return Some(cut(issue, 40));
    }
    let project = text(input, &["project"])?;
    let number = input.get("number")?.as_i64()?;
    Some(format!("{project}-{number}"))
}

/// An MCP tool `mcp__aurora__get_issue` as ("aurora", "get_issue").
pub fn mcp_parts(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

/// The name as read on the page: "aurora · get_issue" for an MCP tool.
pub fn display_name(name: &str) -> String {
    match mcp_parts(name) {
        Some((server, tool)) => format!("{server} · {tool}"),
        None => cut(name, MAX_NAME_CHARS),
    }
}

fn humanize(tool: &str) -> String {
    let mut words = label(tool).to_lowercase();
    if let Some(first) = words.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    words
}

/// What an Aurora tool call does, in words; `None` when the tool is not known.
fn aurora_summary(tool: &str, input: &Value) -> Option<String> {
    let issue = issue_of(input);
    let on = |verb: &str| issue.as_ref().map(|i| format!("{verb} {i}"));
    match tool {
        "get_issue" => on("Read the task"),
        "add_comment" => on("Commented on"),
        "ask_person" => Some("Asked the owner a question".to_string()),
        "list_comments" => on("Read the comments of"),
        "list_runs" => on("Checked the runs of").or_else(|| Some("Listed runs".to_string())),
        "get_run" => input
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| format!("Read run {id}")),
        "update_plan" => Some("Updated the plan".to_string()),
        "list_documents" => Some("Listed the documents".to_string()),
        "get_document" => Some("Read a document".to_string()),
        "move_issue" => {
            let target = text(input, &["column"])
                .map(str::to_string)
                .or_else(|| text(input, &["state_type"]).map(state_words))
                .or_else(|| {
                    input
                        .get("column_id")
                        .and_then(Value::as_i64)
                        .map(|id| format!("column {id}"))
                });
            match (issue.as_ref(), target) {
                (Some(i), Some(t)) => Some(format!("Moved {i} to {t}")),
                (Some(i), None) => Some(format!("Moved {i}")),
                _ => None,
            }
        }
        "update_issue" => on("Updated"),
        "archive_issue" => on("Archived"),
        "unarchive_issue" => on("Restored"),
        "create_issue" => {
            text(input, &["title"]).map(|t| format!("Created an issue: {}", cut(t, 120)))
        }
        "create_follow_up" => {
            text(input, &["title"]).map(|t| format!("Asked another context for: {}", cut(t, 120)))
        }
        "list_issues" => text(input, &["project"]).map(|p| format!("Listed issues in {p}")),
        "get_project" => text(input, &["project"]).map(|p| format!("Read project {p}")),
        "search" => text(input, &["query"]).map(|q| format!("Searched for “{}”", cut(q, 120))),
        _ => None,
    }
}

/// A column's state type as a person says it.
fn state_words(state: &str) -> String {
    match state {
        "backlog" => "the backlog",
        "unstarted" => "To do",
        "started" => "In progress",
        "completed" => "Done",
        "canceled" => "Canceled",
        other => other,
    }
    .to_string()
}

/// What a tool call does, in plain words, for any tool.
pub fn call_summary(name: &str, input: Option<&Value>) -> String {
    let empty = Value::Null;
    let input = input.unwrap_or(&empty);
    let found =
        |names: &[&str]| text(input, names).map(|s| cut(s.lines().next().unwrap_or(""), 160));
    if let Some((_, tool)) = mcp_parts(name) {
        return aurora_summary(tool, input).unwrap_or_else(|| humanize(tool));
    }
    match name {
        "Bash" | "shell" | "local_shell" => found(&["description"])
            .or_else(|| found(&["command"]).map(|c| format!("Ran {c}")))
            .unwrap_or_else(|| "Ran a command".to_string()),
        "Read" | "NotebookRead" => found(&["file_path", "notebook_path"])
            .map_or_else(|| "Read a file".to_string(), |f| format!("Read {f}")),
        "LS" => found(&["path"])
            .map_or_else(|| "Listed a folder".to_string(), |f| format!("Listed {f}")),
        "Edit" | "MultiEdit" | "NotebookEdit" => found(&["file_path", "notebook_path"])
            .map_or_else(|| "Edited a file".to_string(), |f| format!("Edited {f}")),
        "Write" => found(&["file_path"])
            .map_or_else(|| "Wrote a file".to_string(), |f| format!("Wrote {f}")),
        "Grep" => found(&["pattern"]).map_or_else(
            || "Searched the files".to_string(),
            |p| format!("Searched for “{p}”"),
        ),
        "Glob" => found(&["pattern"]).map_or_else(
            || "Listed files".to_string(),
            |p| format!("Found files matching {p}"),
        ),
        "WebFetch" => {
            found(&["url"]).map_or_else(|| "Fetched a page".to_string(), |u| format!("Fetched {u}"))
        }
        "WebSearch" => found(&["query"]).map_or_else(
            || "Searched the web".to_string(),
            |q| format!("Searched the web for “{q}”"),
        ),
        "Task" | "Agent" => found(&["description"]).map_or_else(
            || "Started a sub-agent".to_string(),
            |d| format!("Sub-agent: {d}"),
        ),
        "ToolSearch" => match text(input, &["query"]) {
            Some(query) if query.starts_with("select:") => {
                let count = query.split(',').count();
                format!("Loaded {count} tool{}", if count == 1 { "" } else { "s" })
            }
            Some(query) => format!("Looked for tools: {}", cut(query, 160)),
            None => "Looked for tools".to_string(),
        },
        "TodoWrite" => "Updated the plan".to_string(),
        _ => humanize(name),
    }
}

/// The fields of a call's input that no special view shows already.
pub fn input_fields(name: &str, input: Option<&Value>) -> Vec<Field> {
    let Some(map) = input.and_then(Value::as_object) else {
        return Vec::new();
    };
    // These tools have their own views of their main input.
    let shown: &[&str] = match name {
        "Bash" | "shell" | "local_shell" => &["command", "description"],
        "Write" => &["file_path", "content"],
        "Edit" => &["file_path", "old_string", "new_string"],
        "MultiEdit" => &["file_path", "edits"],
        _ => &[],
    };
    let rest: Map<String, Value> = map
        .iter()
        .filter(|(k, _)| !shown.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    fields(&rest)
}

/// How many entries a Grep or Glob result lists: the lines of its text.
pub fn match_lines(text: &str) -> usize {
    text.lines().filter(|l| !l.trim().is_empty()).count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mcp_names_read_as_server_and_tool() {
        assert_eq!(display_name("mcp__aurora__get_issue"), "aurora · get_issue");
        assert_eq!(display_name("mcp__a__b__c"), "a · b__c");
        assert_eq!(display_name("Bash"), "Bash");
        assert_eq!(display_name("mcp__x"), "mcp__x");
    }

    #[test]
    fn aurora_calls_are_said_in_words() {
        let summary =
            |tool: &str, input: Value| call_summary(&format!("mcp__aurora__{tool}"), Some(&input));
        assert_eq!(
            summary("get_issue", json!({"issue": "AUR-1"})),
            "Read the task AUR-1"
        );
        assert_eq!(
            summary("get_issue", json!({"project": "AUR", "number": 1})),
            "Read the task AUR-1"
        );
        assert_eq!(
            summary("add_comment", json!({"issue": "AUR-1", "body": "x"})),
            "Commented on AUR-1"
        );
        assert_eq!(
            summary(
                "move_issue",
                json!({"issue": "AUR-1", "state_type": "completed"})
            ),
            "Moved AUR-1 to Done"
        );
        assert_eq!(
            summary("list_webhook_deliveries", json!({})),
            "List webhook deliveries"
        );
    }

    #[test]
    fn built_in_tools_are_said_in_words() {
        let say = |name: &str, input: Value| call_summary(name, Some(&input));
        assert_eq!(
            say("Read", json!({"file_path": "src/a.rs"})),
            "Read src/a.rs"
        );
        assert_eq!(
            say("Edit", json!({"file_path": "src/a.rs"})),
            "Edited src/a.rs"
        );
        assert_eq!(say("Bash", json!({"command": "ls -l\nx"})), "Ran ls -l");
        assert_eq!(
            say(
                "Bash",
                json!({"command": "ls", "description": "List files"})
            ),
            "List files"
        );
        assert_eq!(
            say("Grep", json!({"pattern": "fn main"})),
            "Searched for “fn main”"
        );
        assert_eq!(
            say("WebFetch", json!({"url": "https://e.x"})),
            "Fetched https://e.x"
        );
        assert_eq!(
            say("WebSearch", json!({"query": "rust"})),
            "Searched the web for “rust”"
        );
        assert_eq!(say("Strange", json!({})), "Strange");
    }

    #[test]
    fn structured_data_is_fields_never_json_text() {
        let value = json!({
            "title": "Hello", "dueDate": null, "labels": ["a", "b"],
            "children": [{"id": 1}, {"id": 2}, {"id": 3}], "meta": {"x": 1, "y": {"z": 2}},
            "done": true, "count": 3
        });
        let data = data(&value);
        let all: String = data
            .fields
            .iter()
            .map(|f| format!("{}={}\n", f.key, f.value))
            .collect();
        assert!(all.contains("Due date=none"), "{all}");
        assert!(all.contains("Labels=a, b"), "{all}");
        assert!(all.contains("Children=3 items"), "{all}");
        assert!(all.contains("Meta=2 fields"), "{all}");
        assert!(all.contains("Done=yes"), "{all}");
        for c in ['{', '}', '"', '['] {
            assert!(!all.contains(c), "{all}");
        }
    }

    #[test]
    fn a_list_of_records_is_a_table_and_a_wrapper_is_unwrapped() {
        let rows: Vec<Value> = (0..30)
            .map(|i| json!({"id": i, "title": format!("t{i}"), "labels": ["x"], "long": "y".repeat(500)}))
            .collect();
        let wrapped = json!({"ok": true, "status": 200, "data": {"items": rows, "total": 30}});
        let data = data(&wrapped);
        let table = data.table.expect("a table");
        assert_eq!(table.columns, ["Id", "Title"]);
        assert_eq!(table.rows.len(), MAX_ROWS);
        assert_eq!(table.more, 5);
        assert_eq!(
            data.fields,
            [Field {
                key: "Total".into(),
                value: "30".into()
            }]
        );
    }

    #[test]
    fn long_values_are_kept_to_a_bound() {
        let data = data(&json!({"body": "z".repeat(MAX_VALUE_CHARS * 2)}));
        assert_eq!(data.fields[0].value.chars().count(), MAX_VALUE_CHARS + 1);
        assert_eq!(structured("not json"), None);
        assert_eq!(structured("3"), None);
        assert!(structured(" {\"a\":1} ").is_some());
    }

    #[test]
    fn input_fields_leave_out_what_has_its_own_view() {
        let input = json!({"command": "ls", "timeout": 5, "description": "d"});
        let fields = input_fields("Bash", Some(&input));
        assert_eq!(
            fields,
            [Field {
                key: "Timeout".into(),
                value: "5".into()
            }]
        );
        let aurora = json!({"issue": "AUR-1", "labels": ["a"]});
        assert_eq!(
            input_fields("mcp__aurora__update_issue", Some(&aurora)).len(),
            2
        );
        assert!(input_fields("Bash", None).is_empty());
    }

    #[test]
    fn labels_read_as_words() {
        assert_eq!(label("due_date"), "Due date");
        assert_eq!(label("blockedBy"), "Blocked by");
        assert_eq!(label(""), "");
    }
}
