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
    /// The agent's own words: `html`, or `text` when too long to render.
    Agent {
        #[serde(skip_serializing_if = "Option::is_none")]
        html: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    Tool {
        id: String,
        name: String,
        target: String,
        input: String,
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
    /// Start-up and bookkeeping: folded away.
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

/// The items of an `assistant` or `user` line; empty when it has no content.
fn message(object: &Map<String, Value>, from_agent: bool) -> Vec<Item> {
    let content = object.get("message").and_then(|m| m.get("content"));
    let note = |label: &str, text: &str| Item::Note {
        label: label.to_string(),
        text: text.to_string(),
    };
    let blocks = match content {
        Some(Value::String(text)) if from_agent => return vec![agent(text)],
        Some(Value::String(text)) => return vec![note("Message to the agent", text)],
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
                "text" => note("Message to the agent", string(block_object, "text")),
                "thinking" => note("Thinking", string(block_object, "thinking")),
                "tool_use" => Item::Tool {
                    id: string(block_object, "id").to_string(),
                    name: clip(string(block_object, "name")),
                    target: target(block_object.get("input")),
                    input: block_object.get("input").map(pretty).unwrap_or_default(),
                },
                "tool_result" => Item::Result {
                    id: string(block_object, "tool_use_id").to_string(),
                    text: result_text(block_object.get("content")),
                    error: block_object.get("is_error").and_then(Value::as_bool) == Some(true),
                },
                _ => plain("o", &block.to_string()),
            }
        })
        .collect()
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
    let note = |label: String| {
        vec![Item::Note {
            label,
            text: trimmed.to_string(),
        }]
    };
    let items = match string(&object, "type") {
        "assistant" => message(&object, true),
        "user" => message(&object, false),
        "result" => finished(&object, trimmed),
        "system" => match string(&object, "subtype") {
            "init" => note("Session started".to_string()),
            "" => note("System".to_string()),
            other => note(format!("System: {}", clip(other))),
        },
        "stream_event" => note("Partial output".to_string()),
        "rate_limit_event" => {
            let info = object.get("rate_limit_info");
            let status = info
                .and_then(|i| i.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if status.starts_with("allowed") {
                note("Rate limit status".to_string())
            } else {
                vec![Item::Limit {
                    text: info.map_or_else(|| trimmed.to_string(), pretty),
                }]
            }
        }
        _ => limit_item(trimmed).into_iter().collect(),
    };
    if items.is_empty() {
        vec![plain(stream, line)]
    } else if matches!(items.as_slice(), [Item::Limit { .. }])
        && string(&object, "type") != "rate_limit_event"
    {
        // A line of an unknown kind stays visible beside the notice.
        vec![plain(stream, line), items[0].clone()]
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
    fn bookkeeping_is_a_note_that_keeps_the_line() {
        for (line, label) in [
            (
                r#"{"type":"system","subtype":"init","session_id":"s"}"#,
                "Session started",
            ),
            (r#"{"type":"system","subtype":"status"}"#, "System: status"),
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
                    text: line.into()
                }
            );
        }
    }

    #[test]
    fn what_is_not_understood_is_plain_text() {
        for line in [
            "building the project",
            r#"{"type":"assistant","message":{"content":["#,
            r#"{"type":"brand_new","x":"<script>alert(1)</script>"}"#,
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
        let block = one(r#"{"type":"assistant","message":{"content":[{"type":"new_block"}]}}"#);
        assert_eq!(block, plain("o", r#"{"type":"new_block"}"#));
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
