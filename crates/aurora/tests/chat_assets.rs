//! The run chat: its script and stylesheet (`assets/chat/`) and the two seeded
//! runs the page was checked with (`tests/fixtures/chat/`): one holding every
//! kind of item the chat draws, one shaped like a real Claude Code run. The
//! sources are read as text, like the contrast test reads the stylesheet.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

const SCROLLER: &str = include_str!("../assets/chat/message-scroller.js");
const CHAT_JS: &str = include_str!("../assets/chat/chat.js");
const CHAT_CSS: &str = include_str!("../assets/chat/chat.css");
const LICENCE: &str = include_str!("../assets/chat/LICENSE.md");
const APP_CSS: &str = include_str!("../assets/app.css");
const LIBRARY: &str = include_str!("../assets/basecoat/basecoat.css");
const APP_JS: &str = include_str!("../assets/app.js");

#[test]
fn derived_files_carry_the_mit_notice_and_the_licence_text_is_kept() {
    for (name, source) in [
        ("message-scroller.js", SCROLLER),
        ("chat.js", CHAT_JS),
        ("chat.css", CHAT_CSS),
    ] {
        let head: String = source.lines().take(25).collect::<Vec<_>>().join("\n");
        assert!(
            head.contains("MIT License, Copyright (c) 2023 shadcn"),
            "{name} names the licence"
        );
        assert!(
            head.contains("github.com/shadcn-ui/ui"),
            "{name} says where it comes from"
        );
        assert!(head.contains("LICENSE.md"), "{name} points at the text");
    }
    assert!(LICENCE.contains("MIT License"));
    assert!(LICENCE.contains("Copyright (c) 2023 shadcn"));
    assert!(LICENCE.contains("Permission is hereby granted, free of charge"));
    assert!(LICENCE.contains("THE SOFTWARE IS PROVIDED \"AS IS\""));
}

#[test]
fn the_scroller_keeps_the_packages_modes_options_commands_and_attributes() {
    for name in [
        "following-bottom",
        "free-scrolling",
        "anchored-to-message",
        "settling-jump",
        "autoScroll",
        "defaultScrollPosition",
        "scrollEdgeThreshold",
        "scrollPreviousItemPeek",
        "scrollMargin",
        "scrollToEnd",
        "scrollToStart",
        "scrollToMessage",
        "data-message-id",
        "data-scroll-anchor",
        "data-scrollable",
        "data-autoscrolling",
        "data-pending-scroll",
        "data-active",
        "data-message-scroller-spacer",
        "handleContentChange",
        "drainReleasedSpacer",
        "reanchorToAnchoredMessage",
        "getElementScrollTop",
        "getTailSpacerHeight",
    ] {
        assert!(SCROLLER.contains(name), "{name} is in the scroller");
    }
    // The package's numbers.
    for text in [
        "DEFAULT_SCROLL_EDGE_THRESHOLD = 8",
        "DEFAULT_SCROLL_PREVIOUS_ITEM_PEEK = 64",
        "SCROLL_POSITION_EPSILON = 0.5",
        "AUTOSCROLLING_CLEAR_DELAY = 180",
    ] {
        assert!(SCROLLER.contains(text), "{text}");
    }
}

#[test]
fn the_chat_uses_the_slots_of_the_original() {
    for slot in [
        "message",
        "message-content",
        "bubble",
        "bubble-content",
        "trace",
        "trace-line",
        "trace-icon",
        "trace-title",
        "trace-description",
        "trace-collapsible",
        "trace-collapsible-trigger",
        "trace-collapsible-content",
        "trace-collapsible-content-inner",
        "code-block",
        "code-block-header",
        "code-block-title",
        "code-block-actions",
        "code-block-copy-button",
        "code-block-content",
        "code-block-line",
        "message-scroller-item",
    ] {
        let name = format!("'{slot}'");
        assert!(CHAT_JS.contains(&name), "{slot} is drawn");
        let rule = format!("[data-slot=\"{slot}\"]");
        assert!(CHAT_CSS.contains(&rule), "{slot} is styled");
    }
    for kind in [
        "prompt", "agent", "thinking", "tool", "todos", "result", "record", "hook", "start",
        "final", "denial", "limit", "status", "other", "note",
    ] {
        let case = format!("case '{kind}'");
        assert!(CHAT_JS.contains(&case), "{kind} items are drawn");
    }
}

#[test]
fn the_scripts_build_everything_with_text_nodes_and_never_read_or_write_json() {
    for (name, source) in [("chat.js", CHAT_JS), ("message-scroller.js", SCROLLER)] {
        for bad in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "new Function",
            "JSON.parse",
            "JSON.stringify",
            "setAttribute('style'",
            "setAttribute(\"style\"",
            "cssText",
            "style=",
            "http://",
            "https://",
        ] {
            // The licence header names the project's address in a comment, and
            // drawing an SVG needs its namespace name (it is not fetched).
            let code: String = source
                .lines()
                .filter(|l| {
                    let t = l.trim_start();
                    !(t.starts_with('*') || t.starts_with("//") || t.starts_with("/*"))
                })
                .collect::<Vec<_>>()
                .join("\n")
                .replace("'http://www.w3.org/2000/svg'", "");
            assert!(!code.contains(bad), "{name} must not contain {bad}");
        }
    }
    // The agent's markdown is the one text parsed as markup, inert.
    assert_eq!(CHAT_JS.matches("DOMParser").count(), 1);
    // The renderer never touches an element's style; the scroller does so only
    // for the height of its spacer.
    assert!(!CHAT_JS.contains(".style."));
    for line in SCROLLER.lines().filter(|l| l.contains(".style.")) {
        assert!(line.contains("spacer.style."), "{line}");
    }
    // Nothing in the page script draws an item any more.
    for old in ["session-fold", "session-card", "session-item"] {
        assert!(!APP_JS.contains(old), "app.js: {old}");
        assert!(!APP_CSS.contains(old), "app.css: {old}");
    }
}

/// The rules of a stylesheet without its comments.
fn css_rules(css: &str) -> String {
    let mut out = String::new();
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        rest = match rest[start..].find("*/") {
            Some(end) => &rest[start + end + 2..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

#[test]
fn the_stylesheet_uses_only_the_themes_variables_and_nothing_from_outside() {
    let rules = css_rules(CHAT_CSS);
    for outside in ["http:", "https:", "@import", "@font-face", "url("] {
        assert!(!rules.contains(outside), "chat.css must not use {outside}");
    }
    let defined = |name: &str| {
        let property = format!("{name}:");
        APP_CSS.contains(&property) || LIBRARY.contains(&property)
    };
    let mut used = BTreeSet::new();
    let mut rest = rules.as_str();
    while let Some(at) = rest.find("var(--") {
        let tail = &rest[at + 4..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .unwrap_or(tail.len());
        used.insert(tail[..end].to_string());
        rest = &tail[end..];
    }
    assert!(!used.is_empty());
    for name in used {
        assert!(defined(&name), "{name} is defined by the theme or the site");
    }
    // Motion is switched off where the reader asks.
    assert!(CHAT_CSS.contains("prefers-reduced-motion: reduce"));
}

fn seeded_items(fixture: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/chat")
        .join(fixture);
    let text = std::fs::read_to_string(&path).expect("fixture");
    let dir = tempfile::tempdir().expect("temp dir");
    let log = dir.path().join("1.log");
    let mut frames = String::new();
    for (n, line) in text.lines().enumerate() {
        let frame = serde_json::json!({"t": n * 10, "s": "o", "d": format!("{line}\n")});
        frames.push_str(&frame.to_string());
        frames.push('\n');
    }
    std::fs::write(&log, frames).expect("write transcript");
    let page = aurora::session::read(&log, 0, 262_144, true)
        .expect("read")
        .expect("a transcript");
    assert!(page.page.at_end, "{fixture} is read to its end");
    page.items
        .iter()
        .map(|item| serde_json::to_value(item).expect("item"))
        .collect()
}

fn kinds(items: &[Value]) -> BTreeSet<String> {
    items
        .iter()
        .filter_map(|i| i["kind"].as_str().map(str::to_string))
        .collect()
}

fn classes(items: &[Value]) -> BTreeSet<String> {
    items
        .iter()
        .filter(|i| i["kind"] == "tool")
        .filter_map(|i| i["class"].as_str().map(str::to_string))
        .collect()
}

/// Every string an item carries except the agent's rendered markup.
fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(list) => list.iter().for_each(|v| strings(v, out)),
        Value::Object(map) => map
            .iter()
            .filter(|(key, _)| key.as_str() != "html")
            .for_each(|(_, v)| strings(v, out)),
        _ => {}
    }
}

fn no_json_in(items: &[Value], fixture: &str) {
    for item in items {
        let mut texts = Vec::new();
        strings(item, &mut texts);
        for text in texts {
            let trimmed = text.trim();
            let looks = (trimmed.starts_with('{') && trimmed.ends_with('}'))
                || (trimmed.starts_with('[') && trimmed.ends_with(']'));
            assert!(
                !looks || serde_json::from_str::<Value>(trimmed).is_err(),
                "{fixture}: JSON text in an item: {item}"
            );
        }
    }
}

#[test]
fn the_seeded_run_holds_every_kind_the_chat_draws_and_shows_no_json() {
    let items = seeded_items("every-kind.jsonl");
    let kinds = kinds(&items);
    for kind in [
        "start", "hook", "prompt", "thinking", "agent", "todos", "tool", "result", "final",
        "denial", "note",
    ] {
        assert!(kinds.contains(kind), "{kind} in {kinds:?}");
    }
    assert!(
        kinds.contains("other") || kinds.contains("status") || kinds.contains("record"),
        "an unknown line is kept as a quiet one: {kinds:?}"
    );
    let classes = classes(&items);
    for class in [
        "shell", "read", "edit", "write", "search", "web", "agent", "mcp",
    ] {
        assert!(classes.contains(class), "{class} in {classes:?}");
    }
    assert!(
        items
            .iter()
            .any(|i| i["kind"] == "result" && i["error"] == true),
        "a failing call"
    );
    // MCP names read as "server · tool", the whole name stays for the tooltip.
    let get = items
        .iter()
        .find(|i| i["kind"] == "tool" && i["name"] == "mcp__aurora__get_issue")
        .expect("the issue call");
    assert_eq!(get["display"], "aurora · get_issue");
    assert_eq!(get["summary"], "Read the task AUR-1");
    // The large JSON result is fields or a table, with a count of what was left.
    let list = items
        .iter()
        .find(|i| i["kind"] == "result" && i["table"].is_object())
        .expect("a list result as a table");
    assert!(list["table"]["more"].as_u64().unwrap_or(0) > 0, "{list}");
    // The long prompt is whole, the markdown has a table and a code block.
    let prompt = items
        .iter()
        .find(|i| i["kind"] == "prompt")
        .expect("prompt");
    assert!(prompt["text"].as_str().unwrap_or("").lines().count() > 30);
    let reply = items
        .iter()
        .rev()
        .find(|i| i["kind"] == "agent")
        .and_then(|i| i["html"].as_str())
        .expect("rendered reply");
    assert!(reply.contains("<table"), "{reply}");
    assert!(reply.contains("language-rust"), "{reply}");
    no_json_in(&items, "every-kind");
}

#[test]
fn a_copy_of_a_real_claude_runs_shape_reads_as_a_chat_with_no_json() {
    let items = seeded_items("claude-run.jsonl");
    let kinds = kinds(&items);
    for kind in [
        "start", "hook", "prompt", "thinking", "agent", "tool", "result", "final",
    ] {
        assert!(kinds.contains(kind), "{kind} in {kinds:?}");
    }
    // The refused push is both in the result line and as a denied call.
    assert!(
        items.iter().any(|i| i["kind"] == "denial"
            && i["tool"] == "Bash"
            && i["target"].as_str().unwrap_or("").contains("git push")),
        "{items:?}"
    );
    // Every call that was made has its result, and the Aurora tools are told in words.
    let calls: Vec<&Value> = items.iter().filter(|i| i["kind"] == "tool").collect();
    let results: BTreeSet<&str> = items
        .iter()
        .filter(|i| i["kind"] == "result")
        .filter_map(|i| i["id"].as_str())
        .collect();
    assert!(calls.len() >= 8);
    for call in &calls {
        let id = call["id"].as_str().expect("an id");
        assert!(results.contains(id), "a result for {id}");
    }
    let summaries: Vec<&str> = calls.iter().filter_map(|c| c["summary"].as_str()).collect();
    assert!(summaries.contains(&"Read the task AUR-7"), "{summaries:?}");
    assert!(
        summaries.iter().any(|s| s.starts_with("Commented on")),
        "{summaries:?}"
    );
    assert!(
        summaries.iter().any(|s| s.starts_with("Moved")),
        "{summaries:?}"
    );
    no_json_in(&items, "claude-run");
}
