//! A run's transcript read as a session: the JSON lines an agent streams
//! (Claude Code's `stream-json`) turned into items the pages can show.
//!
//! Everything in a transcript is untrusted. Only the `html` of an agent's text
//! is markup, and it comes from [`markdown::render`]; every other field is plain
//! text that the script puts in with `textContent`. A line that is not JSON, or
//! is of a kind not known here, is passed on as plain text, never dropped.
//!
//! A line may arrive in several frames and across pages. [`read`] therefore
//! stops its page before a JSON line that is not complete yet, so the next
//! request reads it whole. A tool call and its result are separate items with
//! the same `id`; the script joins them, which also works across pages.
//!
//! The pages draw the items as a conversation, so an item says what it is
//! (`prompt`, `agent`, `thinking`, `tool`, `todos`, `hook`, ...) and carries the
//! readable parts of the line, never the line itself: a system line or a block
//! of an unknown kind becomes its type and any text it holds.

use std::path::Path;

use aurora_store::marks::{self, Shown};
use maud::html;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::markdown;
use crate::runner::limit;
use crate::session_words::{self as words, Data, Field, Table};
use crate::transcript::{self, Entry, Page};

/// A longer unfinished line is no longer waited for.
const MAX_LINE: usize = 1 << 20;
/// A longer text of the agent is shown as written, not rendered.
const MAX_MARKDOWN: usize = 64 * 1024;
const MAX_TARGET_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Item {
    /// A message to the agent: the prompt that started the run, or a later one.
    Prompt {
        text: String,
    },
    /// The agent's own words: `html`, or `text` when too long to render.
    Agent {
        #[serde(skip_serializing_if = "Option::is_none")]
        html: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Thinking {
        text: String,
    },
    /// `class` groups tools for the icon: `shell`, `read`, `edit`, `write`,
    /// `search`, `web`, `agent`, `mcp` or `tool`. `name` is the tool's own name
    /// (the tooltip), `display` how it reads ("aurora · get_issue") and
    /// `summary` what the call does in words. `body` is the readable main input
    /// (a command, the text written); an edit has `old` and `new`; `fields`
    /// are the other top-level inputs as plain pairs, never JSON text.
    Tool {
        id: String,
        name: String,
        display: String,
        class: &'static str,
        summary: String,
        target: String,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        fields: Vec<Field>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        old: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new: Option<String>,
        /// Lines a file write or edit adds and removes (see [`file_change`]).
        #[serde(skip_serializing_if = "Option::is_none")]
        added: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        removed: Option<usize>,
    },
    /// The agent's task list (`TodoWrite`); a later one replaces the earlier.
    Todos {
        id: String,
        todos: Vec<Todo>,
    },
    /// What a call returned: `text` is its plain text; structured data is in
    /// `fields` or `table`, never as JSON text. `summary` is a short phrase
    /// the server could work out ("12 matches").
    Result {
        id: String,
        text: String,
        error: bool,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        fields: Vec<Field>,
        #[serde(skip_serializing_if = "Option::is_none")]
        table: Option<Table>,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    /// A line that held a JSON object or list: its top-level fields.
    Record {
        fields: Vec<Field>,
        #[serde(skip_serializing_if = "Option::is_none")]
        table: Option<Table>,
    },
    Final {
        ok: bool,
        outcome: String,
        facts: Vec<(&'static str, String)>,
        text: String,
        /// Badges for the marks left out of `text`, as markup.
        #[serde(skip_serializing_if = "Option::is_none")]
        marks: Option<String>,
    },
    Denial {
        tool: String,
        target: String,
    },
    Limit {
        text: String,
    },
    /// The first line of a session.
    Start {
        model: String,
        cwd: String,
    },
    /// A hook of the agent program: `finished` is false for the start line.
    Hook {
        id: String,
        event: String,
        name: String,
        finished: bool,
        ok: bool,
        output: String,
    },
    /// Any other line of the program about itself.
    Status {
        label: String,
        text: String,
    },
    /// A line of a kind not known here: its type and any text it holds.
    Other {
        label: String,
        text: String,
    },
    /// Bookkeeping that is not worth a line: partial output, allowed limits.
    Note {
        label: String,
        text: String,
    },
    /// `stream` is the transcript's: `o`, `e` or `x`.
    Plain {
        stream: &'static str,
        text: String,
    },
}

/// `status` is `pending`, `in_progress` or `completed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Todo {
    pub text: String,
    pub status: String,
}

fn plain(stream: &'static str, text: &str) -> Item {
    Item::Plain {
        stream,
        text: text.to_string(),
    }
}

fn record(value: &Value) -> Item {
    let data = words::data(value);
    Item::Record {
        fields: data.fields,
        table: data.table,
    }
}

fn string<'a>(object: &'a Map<String, Value>, name: &str) -> &'a str {
    object.get(name).and_then(Value::as_str).unwrap_or("")
}

fn clip(text: &str) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(MAX_TARGET_CHARS).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// What a tool call is about: the command, file or address.
fn target(input: Option<&Value>) -> String {
    let Some(input) = input.and_then(Value::as_object) else {
        return String::new();
    };
    let found = [
        "command",
        "file_path",
        "notebook_path",
        "path",
        "url",
        "pattern",
        "query",
        "description",
    ]
    .iter()
    .find_map(|name| input.get(*name).and_then(Value::as_str));
    let found = found.or_else(|| input.values().find_map(Value::as_str));
    clip(found.unwrap_or("").lines().next().unwrap_or(""))
}

/// What a tool result holds: its plain text, and any structured data (text
/// that is a whole JSON object or list) as fields or a table.
fn result_parts(content: Option<&Value>) -> (String, Data) {
    let mut texts: Vec<String> = Vec::new();
    let mut data = Data::default();
    fn take(text: &str, texts: &mut Vec<String>, data: &mut Data) {
        match words::structured(text) {
            Some(value) if data.is_empty() => *data = words::data(&value),
            Some(value) => texts.push(summary_of(&value)),
            None => texts.push(text.to_string()),
        }
    }
    match content {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => take(text, &mut texts, &mut data),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => take(
                        block.get("text").and_then(Value::as_str).unwrap_or(""),
                        &mut texts,
                        &mut data,
                    ),
                    // The data of a picture says nothing as text.
                    Some("image") => texts.push("[image]".to_string()),
                    Some(kind) => texts.push(format!("[{}]", clip(&kind.replace('_', " ")))),
                    None => texts.push("[content]".to_string()),
                }
            }
        }
        Some(other) => data = words::data(other),
    }
    (
        texts.join(
            "
",
        ),
        data,
    )
}

/// A second structured block, as a phrase: what it is made of.
fn summary_of(value: &Value) -> String {
    match value {
        Value::Array(items) => format!("[{} items]", items.len()),
        Value::Object(map) => format!("[{} fields]", map.len()),
        _ => String::new(),
    }
}

fn agent(said: &str) -> Item {
    let Shown { text, badges } = marks::in_run(said);
    let badges = markdown::badges(&badges).into_string();
    // Too long to render, and with no marks to add to it.
    if text.len() > MAX_MARKDOWN && badges.is_empty() {
        Item::Agent {
            html: None,
            text: Some(text.into_owned()),
        }
    } else {
        let html = if text.len() > MAX_MARKDOWN {
            html! { pre { (text) } }
        } else {
            markdown::render(&text)
        };
        Item::Agent {
            html: Some(html.into_string() + &badges),
            text: None,
        }
    }
}

/// An agent whose output is plain text ends it with the same marks: the last
/// lines of standard output are shown like its words.
fn clean_plain_end(items: &mut Vec<Item>) {
    let mut at: Vec<usize> = items
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, item)| {
            !matches!(
                item,
                Item::Plain {
                    stream: "e" | "x",
                    ..
                }
            )
        })
        .map_while(|(at, item)| matches!(item, Item::Plain { stream: "o", .. }).then_some(at))
        .collect();
    at.reverse();
    let lines: Vec<&str> = at
        .iter()
        .filter_map(|at| match &items[*at] {
            Item::Plain { text, .. } => Some(text.trim_end_matches('\n')),
            _ => None,
        })
        .collect();
    let said = lines.join("\n");
    let Shown { text, badges } = marks::in_run(&said);
    if text == said {
        return;
    }
    let mut shown = Vec::new();
    if !text.is_empty() {
        shown.push(plain("o", &text));
    }
    if !badges.is_empty() {
        shown.push(Item::Agent {
            html: Some(markdown::badges(&badges).into_string()),
            text: None,
        });
    }
    let Some(&first) = at.first() else {
        return;
    };
    for at in at.into_iter().rev() {
        items.remove(at);
    }
    items.splice(first..first, shown);
}

/// The first text a line of an unknown kind holds, whatever it is called.
fn any_text(object: &Map<String, Value>) -> String {
    let found = [
        "text",
        "message",
        "result",
        "content",
        "error",
        "description",
        "summary",
        "status",
    ]
    .iter()
    .find_map(|name| match object.get(*name) {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(Value::Object(inner)) => inner
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    });
    found.unwrap_or_default()
}

fn other(label: &str, object: &Map<String, Value>) -> Item {
    Item::Other {
        label: if label.is_empty() {
            "unknown".to_string()
        } else {
            clip(&label.replace('_', " "))
        },
        text: any_text(object),
    }
}

fn tool_class(name: &str) -> &'static str {
    match name {
        "Bash" | "BashOutput" | "KillShell" | "shell" | "local_shell" => "shell",
        "Read" | "NotebookRead" | "LS" => "read",
        "Edit" | "MultiEdit" | "NotebookEdit" => "edit",
        "Write" => "write",
        "Glob" | "Grep" | "WebSearch" | "ToolSearch" => "search",
        "WebFetch" => "web",
        "Task" | "Agent" => "agent",
        _ if name.starts_with("mcp__") => "mcp",
        _ => "tool",
    }
}

fn text_of(input: Option<&Value>, name: &str) -> Option<String> {
    input?.get(name)?.as_str().map(str::to_string)
}

/// The task list of a `TodoWrite` call, or of a plan update of another
/// program or of Aurora's own MCP tool; `None` when the call holds none.
pub(crate) fn todos(name: &str, input: Option<&Value>) -> Option<Vec<Todo>> {
    let (list, text_name) = match name {
        "TodoWrite" => ("todos", "content"),
        _ if name == "update_plan" || name.ends_with("__update_plan") => ("plan", "step"),
        _ => return None,
    };
    let list = input?.get(list)?.as_array()?;
    Some(
        list.iter()
            .filter_map(|entry| {
                let text = entry.get(text_name).and_then(Value::as_str)?;
                let status = entry.get("status").and_then(Value::as_str);
                Some(Todo {
                    text: text.to_string(),
                    status: match status {
                        Some("completed") => "completed",
                        Some("in_progress") => "in_progress",
                        _ => "pending",
                    }
                    .to_string(),
                })
            })
            .collect(),
    )
}

/// What a file write or edit changes: its file and the lines added and
/// removed. A write counts every line it writes as added: what the file held
/// before is not in the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileChange {
    pub file: String,
    pub added: usize,
    pub removed: usize,
}

/// Lines that differ between two texts, as added and removed: what is left
/// once the lines they start and end with alike are set aside.
pub(crate) fn changed_lines(old: &str, new: &str) -> (usize, usize) {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    (new.len() - head - tail, old.len() - head - tail)
}

pub(crate) fn file_change(name: &str, input: Option<&Value>) -> Option<FileChange> {
    let input = input?;
    let file = input.get("file_path").and_then(Value::as_str)?.to_string();
    let text =
        |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    let (added, removed) = match name {
        "Write" => (text(input, "content")?.lines().count(), 0),
        "Edit" => changed_lines(
            &text(input, "old_string").unwrap_or_default(),
            &text(input, "new_string").unwrap_or_default(),
        ),
        "MultiEdit" => input
            .get("edits")
            .and_then(Value::as_array)?
            .iter()
            .map(|edit| {
                changed_lines(
                    &text(edit, "old_string").unwrap_or_default(),
                    &text(edit, "new_string").unwrap_or_default(),
                )
            })
            .fold((0, 0), |(a, r), (add, rem)| (a + add, r + rem)),
        _ => return None,
    };
    Some(FileChange {
        file,
        added,
        removed,
    })
}

fn tool(block: &Map<String, Value>) -> Item {
    let id = string(block, "id").to_string();
    let name = clip(string(block, "name"));
    let input = block.get("input");
    if let Some(todos) = todos(&name, input) {
        return Item::Todos { id, todos };
    }
    let class = tool_class(&name);
    let (mut body, mut old, mut new) = (None, None, None);
    match name.as_str() {
        "Bash" | "shell" | "local_shell" => body = text_of(input, "command"),
        "Write" => body = text_of(input, "content"),
        "Edit" => {
            old = text_of(input, "old_string");
            new = text_of(input, "new_string");
        }
        "MultiEdit" => {
            let edits = input
                .and_then(|i| i.get("edits"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let join = |field: &str| {
                edits
                    .iter()
                    .filter_map(|e| e.get(field).and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n…\n")
            };
            (old, new) = (Some(join("old_string")), Some(join("new_string")));
        }
        _ => {}
    }
    let change = file_change(&name, input);
    Item::Tool {
        id,
        display: words::display_name(&name),
        class,
        summary: words::call_summary(&name, input),
        target: target(input),
        fields: words::input_fields(&name, input),
        added: change.as_ref().map(|c| c.added),
        removed: change.as_ref().map(|c| c.removed),
        name,
        body,
        old,
        new,
    }
}

/// The items of an `assistant` or `user` line; empty when it has no content.
fn message(object: &Map<String, Value>, from_agent: bool) -> Vec<Item> {
    let content = object.get("message").and_then(|m| m.get("content"));
    let prompt = |text: &str| Item::Prompt {
        text: text.to_string(),
    };
    let blocks = match content {
        Some(Value::String(text)) if from_agent => return vec![agent(text)],
        Some(Value::String(text)) => return vec![prompt(text)],
        Some(Value::Array(blocks)) => blocks,
        _ => return Vec::new(),
    };
    blocks
        .iter()
        .map(|block| {
            let Some(block_object) = block.as_object() else {
                return plain("o", &block.to_string());
            };
            match string(block_object, "type") {
                "text" if from_agent => agent(string(block_object, "text")),
                "text" => prompt(string(block_object, "text")),
                "thinking" => Item::Thinking {
                    text: string(block_object, "thinking").to_string(),
                },
                "tool_use" | "server_tool_use" => tool(block_object),
                "tool_result" => {
                    let (text, data) = result_parts(block_object.get("content"));
                    Item::Result {
                        id: string(block_object, "tool_use_id").to_string(),
                        text,
                        error: block_object.get("is_error").and_then(Value::as_bool) == Some(true),
                        fields: data.fields,
                        table: data.table,
                        summary: None,
                    }
                }
                other_type => other(other_type, block_object),
            }
        })
        .collect()
}

/// The hook output: what it said, standard output before standard error.
fn hook_output(object: &Map<String, Value>) -> String {
    let output = string(object, "output");
    if !output.is_empty() {
        return output.to_string();
    }
    [string(object, "stdout"), string(object, "stderr")]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

/// The items of a `system` line.
fn system(object: &Map<String, Value>) -> Vec<Item> {
    let subtype = string(object, "subtype");
    match subtype {
        "init" => vec![Item::Start {
            model: clip(string(object, "model")),
            cwd: string(object, "cwd").to_string(),
        }],
        "hook_started" | "hook_response" => {
            let finished = subtype == "hook_response";
            let failed = object
                .get("exit_code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
                || matches!(string(object, "outcome"), "error" | "failure" | "cancelled");
            let name = string(object, "hook_name");
            let event = match string(object, "hook_event") {
                "" => name.split(':').next().unwrap_or(""),
                event => event,
            };
            vec![Item::Hook {
                id: string(object, "hook_id").to_string(),
                event: clip(event),
                name: clip(name),
                finished,
                ok: !failed,
                output: if finished {
                    hook_output(object)
                } else {
                    String::new()
                },
            }]
        }
        "permission_denied" | "permission_denial" => {
            let tool_name = object
                .get("tool_name")
                .or_else(|| object.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("unknown tool");
            vec![Item::Denial {
                tool: clip(tool_name),
                target: target(object.get("tool_input").or_else(|| object.get("input"))),
            }]
        }
        other_subtype => vec![Item::Status {
            label: if other_subtype.is_empty() {
                "System".to_string()
            } else {
                clip(&other_subtype.replace('_', " "))
            },
            text: any_text(object),
        }],
    }
}

fn finished(object: &Map<String, Value>, line: &str) -> Vec<Item> {
    let subtype = string(object, "subtype");
    let ok = object.get("is_error").and_then(Value::as_bool) != Some(true)
        && (subtype.is_empty() || subtype == "success");
    let outcome = match subtype {
        _ if ok => "Succeeded".to_string(),
        "" | "success" => "Failed".to_string(),
        other => format!("Failed: {}", clip(&other.replace('_', " "))),
    };
    let mut facts = Vec::new();
    let number = |name: &str| object.get(name).and_then(Value::as_u64);
    if let Some(ms) = number("duration_ms") {
        let seconds = ms / 1000;
        let text = if seconds >= 60 {
            format!("{} min {} s", seconds / 60, seconds % 60)
        } else {
            format!("{}.{} s", seconds, ms % 1000 / 100)
        };
        facts.push(("Duration", text));
    }
    if let Some(turns) = number("num_turns") {
        facts.push(("Turns", turns.to_string()));
    }
    let usage = object.get("usage").and_then(Value::as_object);
    let count = |name: &str| usage.and_then(|u| u.get(name)).and_then(Value::as_u64);
    // The same sum as the run's recorded usage.
    if let Some(tokens) = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .filter_map(|name| count(name))
    .reduce(u64::saturating_add)
    {
        facts.push(("Input tokens", tokens.to_string()));
    }
    if let Some(tokens) = count("output_tokens") {
        facts.push(("Output tokens", tokens.to_string()));
    }
    if let Some(cost) = object
        .get("total_cost_usd")
        .or_else(|| object.get("cost_usd"))
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0)
    {
        facts.push(("Cost", format!("${cost:.4}")));
    }
    let said = marks::in_run(string(object, "result"));
    let badges = markdown::badges(&said.badges).into_string();
    let mut items = vec![Item::Final {
        ok,
        outcome,
        facts,
        text: said.text.into_owned(),
        marks: Some(badges).filter(|badges| !badges.is_empty()),
    }];
    if let Some(denials) = object.get("permission_denials").and_then(Value::as_array) {
        items.extend(denials.iter().map(|denial| {
            Item::Denial {
                tool: clip(
                    denial
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown tool"),
                ),
                target: target(denial.get("tool_input")),
            }
        }));
    }
    if let Some(item) = limit_item(line) {
        items.push(item);
    }
    items
}

fn limit_item(line: &str) -> Option<Item> {
    limit::in_line(line)?;
    let text = serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|value| {
            ["result", "message", "error"].iter().find_map(|name| {
                let found = value.get(*name)?;
                found
                    .as_str()
                    .or_else(|| found.get("message")?.as_str())
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| match words::structured(line) {
            Some(_) => "A usage limit was reached.".to_string(),
            None => line.to_string(),
        });
    Some(Item::Limit { text })
}

/// The items of one complete line, without its line ending.
pub fn parse_line(stream: &'static str, line: &str) -> Vec<Item> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if stream != "o" {
        let mut items = vec![plain(stream, line)];
        if stream == "e" {
            items.extend(limit_item(trimmed));
        }
        return items;
    }
    let object = match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(object)) if trimmed.starts_with('{') => object,
        Ok(list @ Value::Array(_)) if trimmed.starts_with('[') => return vec![record(&list)],
        _ => return vec![plain(stream, line)],
    };
    let note = |label: &str| {
        vec![Item::Note {
            label: label.to_string(),
            text: String::new(),
        }]
    };
    let kind = string(&object, "type");
    let items = match kind {
        "assistant" => message(&object, true),
        "user" => message(&object, false),
        "result" => finished(&object, trimmed),
        "system" => system(&object),
        "stream_event" => note("Partial output"),
        "rate_limit_event" => {
            let info = object.get("rate_limit_info");
            let status = info
                .and_then(|i| i.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if status.starts_with("allowed") {
                note("Rate limit status")
            } else {
                vec![Item::Limit {
                    text: info
                        .and_then(Value::as_object)
                        .map_or_else(String::new, |i| {
                            words::fields(i)
                                .iter()
                                .map(|f| format!("{}: {}", f.key, f.value))
                                .collect::<Vec<_>>()
                                .join(" · ")
                        }),
                }]
            }
        }
        "" => limit_item(trimmed).into_iter().collect(),
        // A line of an unknown kind shows its type, beside any notice in it.
        _ => std::iter::once(other(kind, &object))
            .chain(limit_item(trimmed))
            .collect(),
    };
    if kind.is_empty() {
        // An object without a type is shown by its fields, beside any notice.
        std::iter::once(record(&Value::Object(object)))
            .chain(items)
            .collect()
    } else if items.is_empty() {
        // A known kind with nothing in it is still shown, as its type.
        vec![other(kind, &Map::new())]
    } else {
        items
    }
}

/// Words only the pair of a call and its result can say: how many matches a
/// search found. A result whose call is on another page gets none.
fn annotate(items: &mut [Item]) {
    let mut searches: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in items.iter_mut() {
        match item {
            Item::Tool { id, name, .. } if matches!(name.as_str(), "Grep" | "Glob") => {
                searches.insert(id.clone());
            }
            Item::Result {
                id,
                text,
                error: false,
                summary,
                ..
            } if searches.contains(id.as_str()) => {
                let found = words::match_lines(text);
                *summary = Some(match found {
                    0 => "No matches".to_string(),
                    _ if text.trim_start().starts_with("No ") => "No matches".to_string(),
                    1 => "1 match".to_string(),
                    n => format!("{n} matches"),
                });
            }
            _ => {}
        }
    }
}

/// One page of a transcript with its items.
#[derive(Debug)]
pub struct SessionPage {
    pub page: Page,
    pub items: Vec<Item>,
}

/// Like [`transcript::read_page`], with the items of the lines in the page.
/// `complete` says nothing more will be written to the file.
pub fn read(
    path: &Path,
    after: u64,
    limit: usize,
    complete: bool,
) -> std::io::Result<Option<SessionPage>> {
    let Some(first) = transcript::read_page(path, after, limit)? else {
        return Ok(None);
    };
    let mut entries: Vec<Entry> = Vec::new();
    let mut ends: Vec<u64> = Vec::new();
    let mut items = Vec::new();
    // The standard output line still waiting for its end.
    let mut line = String::new();
    // Where the page may end without cutting a JSON line: the entries, items
    // and offset up to there.
    let mut safe = (0, 0, after);
    let mut page = first;
    loop {
        for (entry, end) in page.entries.drain(..).zip(page.ends.drain(..)) {
            match entry.s.as_str() {
                "o" => {
                    for piece in entry.d.split_inclusive('\n') {
                        line.push_str(piece);
                        if piece.ends_with('\n') {
                            items.extend(parse_line("o", line.trim_end_matches(['\r', '\n'])));
                            line.clear();
                        }
                    }
                    // Plain text is shown as it comes, ended or not.
                    if !line.is_empty() && !line.trim_start().starts_with('{') {
                        items.extend(parse_line("o", &line));
                        line.clear();
                    }
                }
                "e" => {
                    for piece in entry.d.lines() {
                        items.extend(parse_line("e", piece));
                    }
                }
                _ => {
                    items.extend(parse_line("o", &line));
                    line.clear();
                    items.extend(parse_line("x", &entry.d));
                }
            }
            entries.push(entry);
            ends.push(end);
            if line.is_empty() {
                safe = (entries.len(), items.len(), end);
            }
        }
        // A line longer than the page: read on until something can be shown.
        if line.is_empty() || safe.0 > 0 || page.at_end || line.len() >= MAX_LINE {
            break;
        }
        match transcript::read_page(path, page.next, limit)? {
            Some(more) if more.next > page.next => page = more,
            _ => break,
        }
    }
    let mut next = page.next;
    let mut at_end = page.at_end;
    if !line.is_empty() {
        if (complete && at_end) || line.len() >= MAX_LINE {
            items.extend(parse_line("o", &line));
        } else {
            entries.truncate(safe.0);
            ends.truncate(safe.0);
            items.truncate(safe.1);
            next = safe.2;
            // Only a line still being written is left behind.
            at_end = at_end && !complete;
        }
    }
    annotate(&mut items);
    if complete && at_end {
        clean_plain_end(&mut items);
    }
    let truncated = entries
        .iter()
        .any(|e| e.is_marker() && e.d.starts_with("transcript truncated"));
    Ok(Some(SessionPage {
        page: Page {
            entries,
            ends,
            next,
            at_end,
            truncated,
        },
        items,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Scrubber, Stream, TranscriptWriter};

    fn one(line: &str) -> Item {
        let mut items = parse_line("o", line);
        assert_eq!(items.len(), 1, "{items:?}");
        items.remove(0)
    }

    #[test]
    fn the_agents_text_is_markdown_without_raw_html_or_loads() {
        let item = one(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"**hi** <img src=x onerror=alert(1)> ![p](https://evil.example/p.png) [j](javascript:alert(1))"}]}}"#,
        );
        let Item::Agent {
            html: Some(html), ..
        } = item
        else {
            panic!("{item:?}");
        };
        assert!(html.contains("<strong>hi</strong>"), "{html}");
        for forbidden in ["<img", "src=\"", "href=\"javascript"] {
            assert!(!html.contains(forbidden), "{html}");
        }
        let long = serde_json::json!({"type":"assistant","message":{"content":"a".repeat(MAX_MARKDOWN + 1)}});
        assert!(matches!(
            one(&long.to_string()),
            Item::Agent {
                html: None,
                text: Some(_)
            }
        ));
    }

    #[test]
    fn tool_calls_and_results_carry_the_same_id() {
        for (input, expected) in [
            (r#"{"command":"cargo test\necho two"}"#, "cargo test"),
            (r#"{"file_path":"src/a.rs","content":"x"}"#, "src/a.rs"),
            (
                r#"{"url":"https://example.com/x"}"#,
                "https://example.com/x",
            ),
            (r#"{"other":"thing"}"#, "thing"),
            ("{}", ""),
        ] {
            let line = format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{input}}}]}}}}"#
            );
            let item = one(&line);
            assert!(
                matches!(&item, Item::Tool { id, name, target, .. }
                    if id == "t1" && name == "Bash" && target == expected),
                "{item:?}"
            );
        }
        let ok = one(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"out"}]}}"#,
        );
        assert_eq!(
            ok,
            Item::Result {
                id: "t1".into(),
                text: "out".into(),
                error: false,
                fields: vec![],
                table: None,
                summary: None,
            }
        );
        let bad = one(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":[{"type":"text","text":"no"},{"type":"image","source":{"data":"AAAA"}}]}]}}"#,
        );
        assert_eq!(
            bad,
            Item::Result {
                id: "t2".into(),
                text: "no\n[image]".into(),
                error: true,
                fields: vec![],
                table: None,
                summary: None,
            }
        );
    }

    #[test]
    fn the_final_result_its_denials_and_a_limit() {
        let items = parse_line(
            "o",
            r#"{"type":"result","subtype":"success","duration_ms":65400,"num_turns":3,"total_cost_usd":0.5,"result":"Done","usage":{"input_tokens":1,"cache_read_input_tokens":2,"output_tokens":4},"permission_denials":[{"tool_name":"Bash","tool_input":{"command":"rm x"}}]}"#,
        );
        assert_eq!(
            items,
            [
                Item::Final {
                    ok: true,
                    outcome: "Succeeded".into(),
                    facts: vec![
                        ("Duration", "1 min 5 s".into()),
                        ("Turns", "3".into()),
                        ("Input tokens", "3".into()),
                        ("Output tokens", "4".into()),
                        ("Cost", "$0.5000".into()),
                    ],
                    text: "Done".into(),
                    marks: None,
                },
                Item::Denial {
                    tool: "Bash".into(),
                    target: "rm x".into()
                },
            ]
        );
        let failed = one(r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#);
        assert!(
            matches!(&failed, Item::Final { ok: false, outcome, facts, .. }
                if outcome == "Failed: error max turns" && facts.is_empty()),
            "{failed:?}"
        );
        let limited = parse_line(
            "o",
            r#"{"type":"result","is_error":true,"result":"Claude AI usage limit reached|1760000000"}"#,
        );
        assert!(
            matches!(
                limited.as_slice(),
                [Item::Final { ok: false, .. }, Item::Limit { .. }]
            ),
            "{limited:?}"
        );
        assert!(matches!(
            parse_line("e", "5-hour limit reached").as_slice(),
            [Item::Plain { stream: "e", .. }, Item::Limit { .. }]
        ));
        assert!(matches!(
            one(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#),
            Item::Limit { .. }
        ));
    }

    #[test]
    fn bookkeeping_is_a_note_without_the_line() {
        for (line, label) in [
            (r#"{"type":"stream_event","event":{}}"#, "Partial output"),
            (
                r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#,
                "Rate limit status",
            ),
        ] {
            assert_eq!(
                one(line),
                Item::Note {
                    label: label.into(),
                    text: String::new()
                }
            );
        }
    }

    #[test]
    fn a_session_start_hooks_and_other_system_lines_are_short_items() {
        assert_eq!(
            one(
                r#"{"type":"system","subtype":"init","model":"m-1","cwd":"C:\\work","tools":["a"]}"#
            ),
            Item::Start {
                model: "m-1".into(),
                cwd: "C:\\work".into()
            }
        );
        assert_eq!(
            one(
                r#"{"type":"system","subtype":"hook_started","hook_id":"h1","hook_name":"SessionStart:startup","hook_event":"SessionStart"}"#
            ),
            Item::Hook {
                id: "h1".into(),
                event: "SessionStart".into(),
                name: "SessionStart:startup".into(),
                finished: false,
                ok: true,
                output: String::new()
            }
        );
        assert_eq!(
            one(
                r#"{"type":"system","subtype":"hook_response","hook_id":"h1","hook_name":"SessionStart:startup","stdout":"hello","stderr":"warn","exit_code":0,"outcome":"success"}"#
            ),
            Item::Hook {
                id: "h1".into(),
                event: "SessionStart".into(),
                name: "SessionStart:startup".into(),
                finished: true,
                ok: true,
                output: "hello\nwarn".into()
            }
        );
        let failed = one(
            r#"{"type":"system","subtype":"hook_response","hook_name":"PreToolUse:Bash","output":"no","exit_code":2}"#,
        );
        assert!(
            matches!(&failed, Item::Hook { event, ok: false, output, .. }
                if event == "PreToolUse" && output == "no"),
            "{failed:?}"
        );
        assert_eq!(
            one(
                r#"{"type":"system","subtype":"permission_denied","tool_name":"Bash","tool_input":{"command":"rm x"}}"#
            ),
            Item::Denial {
                tool: "Bash".into(),
                target: "rm x".into()
            }
        );
        assert_eq!(
            one(r#"{"type":"system","subtype":"thinking_tokens","tokens":5}"#),
            Item::Status {
                label: "thinking tokens".into(),
                text: String::new()
            }
        );
        assert_eq!(
            one(r#"{"type":"system","subtype":"status","status":"compacting"}"#),
            Item::Status {
                label: "status".into(),
                text: "compacting".into()
            }
        );
    }

    #[test]
    fn thinking_prompts_and_todo_lists_are_their_own_items() {
        assert_eq!(
            one(
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm","signature":"s"}]}}"#
            ),
            Item::Thinking { text: "hmm".into() }
        );
        assert_eq!(
            one(r#"{"type":"user","message":{"content":"continue"}}"#),
            Item::Prompt {
                text: "continue".into()
            }
        );
        assert_eq!(
            one(r#"{"type":"user","message":{"content":[{"type":"text","text":"more"}]}}"#),
            Item::Prompt {
                text: "more".into()
            }
        );
        let list = one(
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"w1","name":"TodoWrite","input":{"todos":[
                {"content":"a","status":"completed","activeForm":"A"},
                {"content":"b","status":"in_progress"},
                {"content":"c","status":"odd"},{"status":"pending"}]}}]}}"#
                .replace('\n', "")
                .as_str(),
        );
        let todo = |text: &str, status: &str| Todo {
            text: text.into(),
            status: status.into(),
        };
        assert_eq!(
            list,
            Item::Todos {
                id: "w1".into(),
                todos: vec![
                    todo("a", "completed"),
                    todo("b", "in_progress"),
                    todo("c", "pending")
                ]
            }
        );
        // A call without a list is an ordinary tool call.
        assert!(matches!(
            one(
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"w2","name":"TodoWrite","input":{}}]}}"#
            ),
            Item::Tool { .. }
        ));
    }

    #[test]
    fn a_tool_call_says_what_it_does_readably() {
        let call = |name: &str, input: &str| {
            one(&format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t","name":"{name}","input":{input}}}]}}}}"#
            ))
        };
        let Item::Tool {
            class,
            body,
            fields,
            summary,
            ..
        } = call("Bash", r#"{"command":"cargo test\necho 2","timeout":5}"#)
        else {
            panic!("not a tool");
        };
        assert_eq!(class, "shell");
        assert_eq!(body.as_deref(), Some("cargo test\necho 2"));
        assert_eq!(summary, "Ran cargo test");
        assert_eq!(
            fields,
            [Field {
                key: "Timeout".into(),
                value: "5".into()
            }]
        );
        let Item::Tool {
            class,
            target,
            old,
            new,
            body,
            ..
        } = call(
            "Edit",
            r#"{"file_path":"src/a.rs","old_string":"x","new_string":"y"}"#,
        )
        else {
            panic!("not a tool");
        };
        assert_eq!(
            (class, target.as_str(), old.as_deref(), new.as_deref(), body),
            ("edit", "src/a.rs", Some("x"), Some("y"), None)
        );
        let Item::Tool { old, new, .. } = call(
            "MultiEdit",
            r#"{"file_path":"f","edits":[{"old_string":"a","new_string":"b"},{"old_string":"c","new_string":"d"}]}"#,
        ) else {
            panic!("not a tool");
        };
        assert_eq!(old.as_deref(), Some("a\n…\nc"));
        assert_eq!(new.as_deref(), Some("b\n…\nd"));
        for (name, class) in [
            ("Write", "write"),
            ("Read", "read"),
            ("Grep", "search"),
            ("WebFetch", "web"),
            ("Task", "agent"),
            ("mcp__x__y", "mcp"),
            ("Whatever", "tool"),
        ] {
            let Item::Tool { class: got, .. } = call(name, "{}") else {
                panic!("not a tool");
            };
            assert_eq!(got, class, "{name}");
        }
    }

    #[test]
    fn a_result_pairs_with_its_call_by_id_across_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.log");
        let writer =
            TranscriptWriter::create(&path, transcript::DEFAULT_MAX_BYTES, Scrubber::new())
                .unwrap();
        writer.push(
            Stream::Out,
            br#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"command":"ls"}}]}}
"#,
        );
        writer.push(
            Stream::Out,
            br#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","is_error":true,"content":"boom"}]}}
"#,
        );
        writer.finish(None);
        let mut items = Vec::new();
        let mut at = 0;
        loop {
            let read = read(&path, at, 1, true).unwrap().unwrap();
            items.extend(read.items);
            if read.page.next == at {
                break;
            }
            at = read.page.next;
        }
        let call_id = items.iter().find_map(|i| match i {
            Item::Tool { id, .. } => Some(id.clone()),
            _ => None,
        });
        let result = items.iter().find_map(|i| match i {
            Item::Result { id, error, .. } => Some((id.clone(), *error)),
            _ => None,
        });
        assert_eq!(call_id.as_deref(), Some("c1"));
        assert_eq!(result, Some(("c1".to_string(), true)));
    }

    #[test]
    fn a_line_of_an_unknown_kind_shows_its_type_and_text_never_the_json() {
        let unknown =
            one(r#"{"type":"brand_new","message":"<script>x</script>","secret_blob":{"a":1}}"#);
        assert_eq!(
            unknown,
            Item::Other {
                label: "brand new".into(),
                text: "<script>x</script>".into()
            }
        );
        assert_eq!(
            one(r#"{"type":"brand_new","x":1}"#),
            Item::Other {
                label: "brand new".into(),
                text: String::new()
            }
        );
        assert_eq!(
            one(r#"{"type":"assistant","message":{"content":[{"type":"new_block","text":"t"}]}}"#),
            Item::Other {
                label: "new block".into(),
                text: "t".into()
            }
        );
    }

    #[test]
    fn what_is_not_understood_is_plain_text() {
        for line in [
            "building the project",
            r#"{"type":"assistant","message":{"content":["#,
            "null",
            "<script>alert(1)</script>",
        ] {
            assert_eq!(one(line), plain("o", line));
        }
        // Objects and lists are shown by their fields, never as written.
        assert!(matches!(
            one(r#"{"total_cost_usd":1}"#),
            Item::Record { fields, .. } if fields[0].value == "1"
        ));
        assert!(matches!(one("[1,2]"), Item::Record { fields, .. } if fields.len() == 2));
        assert_eq!(
            one(r#"{"type":"assistant"}"#),
            Item::Other {
                label: "assistant".into(),
                text: String::new()
            }
        );
        let deep = "{\"a\":".repeat(5000);
        assert_eq!(one(&deep), plain("o", &deep));
        assert!(parse_line("o", "  ").is_empty());
    }

    #[test]
    fn a_split_line_is_read_whole_whatever_the_page_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.log");
        let writer =
            TranscriptWriter::create(&path, transcript::DEFAULT_MAX_BYTES, Scrubber::new())
                .unwrap();
        let long = "é".repeat(20_000);
        let call = serde_json::json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"t","content":long}]}});
        writer.push(Stream::Out, b"before\n");
        writer.push(Stream::Out, format!("{call}\nafter\n").as_bytes());
        writer.push(Stream::Out, br#"{"type":"system","#);
        writer.finish(None);

        for limit in [1, 100, transcript::MAX_PAGE_BYTES] {
            let mut at = 0;
            let mut items = Vec::new();
            loop {
                let read = read(&path, at, limit, false).unwrap().unwrap();
                items.extend(read.items);
                if read.page.next == at {
                    break;
                }
                at = read.page.next;
            }
            assert_eq!(items.len(), 3, "limit {limit}: {items:?}");
            assert!(matches!(&items[1], Item::Result { text, .. } if *text == long));
            assert_eq!(items[2], plain("o", "after"));
            // Once nothing more is coming the unfinished line shows too.
            let rest = read(&path, at, limit, true).unwrap().unwrap();
            assert_eq!(rest.items, [plain("o", r#"{"type":"system","#)]);
            assert!(rest.page.at_end);
        }
        assert!(
            read(&dir.path().join("none"), 0, 1, true)
                .unwrap()
                .is_none()
        );
    }

    /// Every text an item carries, to look for JSON in.
    fn texts(item: &Item) -> Vec<String> {
        let mut out = Vec::new();
        let mut fields = |fields: &[Field], table: &Option<Table>| {
            for f in fields {
                out.extend([f.key.clone(), f.value.clone()]);
            }
            if let Some(t) = table {
                out.extend(t.columns.iter().cloned());
                out.extend(t.rows.iter().flatten().cloned());
            }
        };
        match item {
            Item::Tool {
                display,
                summary,
                target,
                fields: f,
                ..
            } => {
                fields(f, &None);
                return [display, summary, target]
                    .into_iter()
                    .cloned()
                    .chain(out)
                    .collect();
            }
            Item::Result {
                text,
                fields: f,
                table,
                summary,
                ..
            } => {
                fields(f, table);
                out.push(text.clone());
                out.extend(summary.clone());
            }
            Item::Record { fields: f, table } => fields(f, table),
            Item::Limit { text } | Item::Other { text, .. } | Item::Status { text, .. } => {
                out.push(text.clone());
            }
            _ => {}
        }
        out
    }

    fn looks_like_json(text: &str) -> bool {
        let t = text.trim();
        t.starts_with('{') || t.starts_with('[') || t.contains("\":") || t.contains("{\"")
    }

    #[test]
    fn an_aurora_result_with_large_json_is_words_and_fields() {
        let data = serde_json::json!({
            "id": 5, "identifier": "AUR-1", "title": "Write a hello file",
            "column": {"id": 4, "name": "Canceled"}, "label_names": ["a", "b"],
            "children": [{"id": 1}, {"id": 2}],
            "description": "d".repeat(9000)
        });
        let line = serde_json::json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"m1","content":[
                {"type":"text","text":"AUR-1 \"Write a hello file\" in Canceled (canceled)"},
                {"type":"text","text":data.to_string()}]}]}})
        .to_string();
        let item = one(&line);
        let Item::Result {
            text,
            fields,
            table,
            ..
        } = &item
        else {
            panic!("{item:?}");
        };
        assert_eq!(text, "AUR-1 \"Write a hello file\" in Canceled (canceled)");
        assert!(table.is_none());
        let get = |key: &str| {
            fields
                .iter()
                .find(|f| f.key == key)
                .map(|f| f.value.as_str())
        };
        assert_eq!(get("Title"), Some("Write a hello file"));
        assert_eq!(get("Column"), Some("2 fields"));
        assert_eq!(get("Children"), Some("2 items"));
        assert_eq!(get("Label names"), Some("a, b"));
        assert!(get("Description").is_some_and(|d| d.chars().count() > 1000));
        // The one JSON-looking string is the summary the program wrote itself.
        for part in texts(&item) {
            assert!(!part.contains("\"id\""), "{part}");
        }
        // A result that is only JSON text has no text left.
        let only = one(
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"m2","content":"{\"ok\":true,\"data\":[{\"id\":1,\"name\":\"a\"},{\"id\":2,\"name\":\"b\"}]}"}]}}"#,
        );
        let Item::Result { text, table, .. } = &only else {
            panic!("{only:?}");
        };
        assert_eq!(text, "");
        assert_eq!(table.as_ref().map(|t| t.rows.len()), Some(2));
    }

    #[test]
    fn nothing_in_the_items_is_json_whatever_the_tool() {
        let nested = r#"{"a":{"b":[1,2,{"c":"d"}]},"list":[{"x":1},{"x":2}],"s":"t"}"#;
        let call = |name: &str, input: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"u","name":"{name}","input":{input}}}]}}}}"#
            )
        };
        let result = |content: &str| {
            serde_json::json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"u","content":content}]}})
            .to_string()
        };
        let mut lines = Vec::new();
        for name in [
            "Bash",
            "Read",
            "Edit",
            "Write",
            "Grep",
            "Glob",
            "WebFetch",
            "WebSearch",
            "Task",
            "Unknown",
            "mcp__aurora__get_issue",
            "mcp__other__thing",
        ] {
            lines.push(call(name, nested));
            lines.push(result(nested));
            lines.push(result("[1,2,3]"));
        }
        lines.push(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":5,"nest":{"a":1}}}"#.into());
        lines.push(r#"{"type":"brand_new","message":"hi","blob":{"a":1}}"#.into());
        lines.push(r#"{"no_type":{"a":[1]}}"#.into());
        lines.push(r#"[{"a":1}]"#.into());
        for line in &lines {
            for item in parse_line("o", line) {
                for part in texts(&item) {
                    assert!(!looks_like_json(&part), "{part:?} from {item:?}");
                }
            }
        }
    }

    #[test]
    fn a_search_result_says_how_many_matches_and_an_mcp_name_reads_plainly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.log");
        let writer =
            TranscriptWriter::create(&path, transcript::DEFAULT_MAX_BYTES, Scrubber::new())
                .unwrap();
        writer.push(
            Stream::Out,
            br#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"g","name":"Grep","input":{"pattern":"fn "}},{"type":"tool_use","id":"m","name":"mcp__aurora__get_issue","input":{"issue":"AUR-1"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"g","content":"a.rs\nb.rs\n"},{"type":"tool_result","tool_use_id":"m","content":"x"}]}}
"#,
        );
        writer.finish(None);
        let items = read(&path, 0, transcript::MAX_PAGE_BYTES, true)
            .unwrap()
            .unwrap()
            .items;
        assert!(
            matches!(&items[1], Item::Tool { display, name, summary, .. }
            if display == "aurora · get_issue" && name == "mcp__aurora__get_issue"
                && summary == "Read the task AUR-1")
        );
        assert!(matches!(&items[2], Item::Result { summary: Some(s), .. } if s == "2 matches"));
        assert!(matches!(&items[3], Item::Result { summary: None, .. }));
    }

    #[test]
    fn marks_are_badges_in_the_words_and_the_result_of_a_run() {
        let said =
            one(r#"{"type":"assistant","message":{"content":"Done.\nNOT_FINISHED: no disk"}}"#);
        let Item::Agent {
            html: Some(html), ..
        } = said
        else {
            panic!("{said:?}");
        };
        assert!(!html.contains("NOT_FINISHED"), "{html}");
        assert!(html.contains(">Not finished</span>no disk"), "{html}");
        let end = one(r#"{"type":"result","result":"Done.\nFINISHED"}"#);
        assert!(
            matches!(&end, Item::Final { text, marks: Some(marks), .. }
                if text == "Done." && marks.contains("Finished")),
            "{end:?}"
        );
    }

    #[test]
    fn marks_that_end_plain_output_are_badges() {
        let mut items = vec![
            plain("o", "end with FINISHED"),
            plain("o", "Done."),
            plain("o", "FINISHED"),
            plain("x", "exit 0"),
        ];
        clean_plain_end(&mut items);
        assert_eq!(items[0], plain("o", "end with FINISHED\nDone."));
        assert!(
            matches!(&items[1], Item::Agent { html: Some(html), .. } if html.contains("Finished")),
            "{items:?}"
        );
        assert_eq!(items[2], plain("x", "exit 0"));
        assert_eq!(items.len(), 3);
    }
}
