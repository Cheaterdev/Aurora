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

use serde::Serialize;
use serde_json::{Map, Value};

use crate::markdown;
use crate::runner::limit;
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
    /// `search`, `web`, `agent`, `mcp` or `tool`. `body` is the readable main
    /// input (a command, the text written); an edit has `old` and `new`.
    Tool {
        id: String,
        name: String,
        class: &'static str,
        target: String,
        input: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        old: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new: Option<String>,
    },
    /// The agent's task list (`TodoWrite`); a later one replaces the earlier.
    Todos {
        id: String,
        todos: Vec<Todo>,
    },
    Result {
        id: String,
        text: String,
        error: bool,
    },
    Final {
        ok: bool,
        outcome: String,
        facts: Vec<(&'static str, String)>,
        text: String,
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

fn string<'a>(object: &'a Map<String, Value>, name: &str) -> &'a str {
    object.get(name).and_then(Value::as_str).unwrap_or("")
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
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

/// The text of a tool result: a string, or a list of blocks.
fn result_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| match block.get("type").and_then(Value::as_str) {
                Some("text") => block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                // The data of a picture says nothing as text.
                Some("image") => "[image]".to_string(),
                _ => pretty(block),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => pretty(other),
    }
}

fn agent(text: &str) -> Item {
    if text.len() > MAX_MARKDOWN {
        Item::Agent {
            html: None,
            text: Some(text.to_string()),
        }
    } else {
        Item::Agent {
            html: Some(markdown::render(text).into_string()),
            text: None,
        }
    }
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
/// program; `None` when the call holds none.
fn todos(name: &str, input: Option<&Value>) -> Option<Vec<Todo>> {
    let (list, text_name) = match name {
        "TodoWrite" => ("todos", "content"),
        "update_plan" => ("plan", "step"),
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
    Item::Tool {
        id,
        name,
        class,
        target: target(input),
        input: input.map(pretty).unwrap_or_default(),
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
                "tool_result" => Item::Result {
                    id: string(block_object, "tool_use_id").to_string(),
                    text: result_text(block_object.get("content")),
                    error: block_object.get("is_error").and_then(Value::as_bool) == Some(true),
                },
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
    let mut items = vec![Item::Final {
        ok,
        outcome,
        facts,
        text: string(object, "result").to_string(),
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
        .unwrap_or_else(|| line.to_string());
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
                    text: info.map_or_else(|| trimmed.to_string(), pretty),
                }]
            }
        }
        "" => limit_item(trimmed).into_iter().collect(),
        // A line of an unknown kind shows its type, beside any notice in it.
        _ => std::iter::once(other(kind, &object))
            .chain(limit_item(trimmed))
            .collect(),
    };
    if items.is_empty() {
        vec![plain(stream, line)]
    } else if kind.is_empty() {
        // An object without a type is shown as written, beside the notice.
        std::iter::once(plain(stream, line)).chain(items).collect()
    } else {
        items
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
                error: false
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
                error: true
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
            class, body, input, ..
        } = call("Bash", r#"{"command":"cargo test\necho 2"}"#)
        else {
            panic!("not a tool");
        };
        assert_eq!(class, "shell");
        assert_eq!(body.as_deref(), Some("cargo test\necho 2"));
        assert!(input.contains("\"command\""));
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
            r#"{"total_cost_usd":1}"#,
            r#"{"type":"assistant"}"#,
            "[1,2]",
            "null",
            "<script>alert(1)</script>",
        ] {
            assert_eq!(one(line), plain("o", line));
        }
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
}
