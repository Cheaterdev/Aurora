//! The canvas of a definition, drawn as SVG on the server: a card for each
//! node where it was placed (or in rows by its distance from the links that
//! start the workflow), an element for "any event of the project", and an arrow
//! for each link. The script moves them and routes the arrows again. It reads
//! the draft as loose JSON, so a definition with problems is still drawn.

use std::collections::BTreeMap;

use aurora_store::workflow_layout::{Layout, START};
use aurora_store::workflows::Problem;
use maud::{Markup, html};
use serde_json::Value;

const NODE_W: i32 = 200;
const NODE_H: i32 = 72;
const COLUMN: i32 = 280;
// Leaves room between two rows for the labels of three links, one above another.
const ROW: i32 = 200;
const MARGIN: i32 = 40;
const PER_ROW: usize = 3;

pub fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// A label cut to `most` characters.
fn short(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_string();
    }
    let cut: String = text.chars().take(most.saturating_sub(1)).collect();
    format!("{cut}\u{2026}")
}

fn trigger_words(on: &str) -> &str {
    match on {
        "issue.created" => "card created",
        "issue.updated" => "card changed",
        "issue.moved" => "card moved",
        "issue.archived" => "card archived",
        "issue.unarchived" => "card restored",
        "issue.removal_requested" => "removal requested",
        "comment.created" => "comment added",
        "link.added" => "card link added",
        "link.removed" => "card link removed",
        "run.finished" => "run finished",
        "run.limit_hit" => "run hit a limit",
        other => other,
    }
}

fn action_words(kind: &str) -> &str {
    match kind {
        "start_node" => "start",
        "delegate" => "hand over",
        "create_card" => "create a card",
        "comment" => "comment",
        "move" => "move the card",
        other => other,
    }
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(list) => list.iter().map(plain).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

/// A condition in words; empty when it always holds.
fn condition_words(condition: &Value, depth: usize) -> String {
    // The store refuses deeper ones; a draft may still hold one.
    if depth > 8 {
        return "\u{2026}".into();
    }
    for (name, joint) in [("all", " and "), ("any", " or ")] {
        if let Some(list) = condition.get(name).and_then(Value::as_array) {
            let parts: Vec<String> = list
                .iter()
                .map(|c| condition_words(c, depth + 1))
                .filter(|words| !words.is_empty())
                .collect();
            return parts.join(joint);
        }
    }
    if let Some(inner) = condition.get("not") {
        return format!("not ({})", condition_words(inner, depth + 1));
    }
    let field = text(condition, "field");
    if field.is_empty() {
        return String::new();
    }
    let op = match text(condition, "op") {
        "eq" => "is",
        "ne" => "is not",
        "in" => "is one of",
        other => other,
    };
    let value = condition.get("value").map_or_else(String::new, plain);
    format!("{field} {op} {value}")
}

/// What a link does, and under which condition, in plain words.
fn link_words(link: &Value) -> (String, String) {
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    let first = format!(
        "{}: {}",
        trigger_words(text(link, "on")),
        action_words(kind)
    );
    let mut second = link
        .get("condition")
        .map(|c| condition_words(c, 0))
        .filter(|words| !words.is_empty())
        .map_or_else(String::new, |words| format!("if {words}"));
    if link.get("requires_confirmation") == Some(&Value::Bool(true)) {
        if !second.is_empty() {
            second.push_str(", ");
        }
        second.push_str("a person confirms");
    }
    (first, second)
}

/// Each node's row: the fewest links from a start, unreached nodes last.
fn rows(nodes: &[Value], links: &[Value], index: &BTreeMap<&str, usize>) -> Vec<usize> {
    let end = |link: &Value, key| index.get(text(link, key)).copied();
    let mut depth: Vec<Option<usize>> = vec![None; nodes.len()];
    for link in links.iter().filter(|l| text(l, "from").is_empty()) {
        if let Some(to) = end(link, "to") {
            depth[to] = Some(0);
        }
    }
    for step in 0..nodes.len() {
        for link in links {
            if let (Some(from), Some(to)) = (end(link, "from"), end(link, "to"))
                && depth[from] == Some(step)
                && depth[to].is_none()
            {
                depth[to] = Some(step + 1);
            }
        }
    }
    let last = depth.iter().flatten().max().map_or(0, |d| d + 1);
    let depth: Vec<usize> = depth.into_iter().map(|d| d.unwrap_or(last)).collect();
    let mut order: Vec<usize> = (0..nodes.len()).collect();
    order.sort_by_key(|&i| depth[i]);
    // A crowded depth takes more than one row.
    let mut row = vec![0; nodes.len()];
    let (mut at, mut used, mut previous) = (0, 0, None);
    for i in order {
        if previous.is_some_and(|p| p != depth[i]) || used == PER_ROW {
            at += 1;
            used = 0;
        }
        row[i] = at;
        used += 1;
        previous = Some(depth[i]);
    }
    row
}

/// The automatic position of each node; the start element sits above them.
fn automatic(nodes: &[Value], links: &[Value], index: &BTreeMap<&str, usize>) -> Vec<[i32; 2]> {
    let mut taken: BTreeMap<usize, i32> = BTreeMap::new();
    rows(nodes, links, index)
        .into_iter()
        .map(|row| {
            let column = taken.entry(row).or_insert(0);
            let y = MARGIN + ROW * i32::try_from(row + 1).unwrap_or(0);
            let at = [MARGIN + *column * COLUMN, y];
            *column += 1;
            at
        })
        .collect()
}

/// What is wrong with item `i` of `list`, in one line; empty when nothing is.
fn wrong(problems: &[Problem], list: &str, i: usize) -> String {
    let own = format!("{list}[{i}]");
    problems
        .iter()
        .filter(|p| p.path.starts_with(&own))
        .map(|p| p.message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn canvas(def: &Value, layout: &Layout, problems: &[Problem]) -> Markup {
    let nodes = items(def, "nodes");
    let links = items(def, "links");
    let index: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (text(n, "key"), i))
        .collect();
    let auto = automatic(nodes, links, &index);
    let place: Vec<[i32; 2]> = nodes
        .iter()
        .zip(&auto)
        .map(|(node, auto)| *layout.get(text(node, "key")).unwrap_or(auto))
        .collect();
    let start_auto = [MARGIN, MARGIN];
    let start = *layout.get(START).unwrap_or(&start_auto);
    let started = links.iter().any(|l| text(l, "from").is_empty());
    let all = place.iter().chain(started.then_some(&start));
    let left = all.clone().map(|p| p[0]).min().unwrap_or(0) - MARGIN;
    let top = all.clone().map(|p| p[1]).min().unwrap_or(0) - MARGIN;
    let right = all.clone().map(|p| p[0]).max().unwrap_or(0) + NODE_W + 3 * MARGIN;
    let bottom = all.map(|p| p[1]).max().unwrap_or(0) + NODE_H + 2 * MARGIN;
    let (width, height) = (right - left, bottom - top);
    let end = |link: &Value, key| index.get(text(link, key)).copied();
    html! {
        div.wf-canvas data-wf-canvas {
            @if nodes.is_empty() {
                p.empty { "No nodes yet." }
            } @else {
                svg viewBox={ (left) " " (top) " " (width) " " (height) } width=(width)
                    height=(height) tabindex="0" role="group"
                    aria-label="Nodes and links of the workflow" {
                    defs {
                        marker #wf-arrow viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7"
                            markerHeight="7" orient="auto-start-reverse" {
                            path.wf-head d="M0 0 L10 5 L0 10 z" {}
                        }
                    }
                    @for (i, link) in links.iter().enumerate() {
                        @let from = end(link, "from");
                        @let to = end(link, "to");
                        @if from.is_some() || to.is_some() {
                            @let a = from.map_or(start, |n| place[n]);
                            @let a = [a[0] + NODE_W / 2, a[1] + NODE_H];
                            @let b = to.map_or([a[0], a[1] + MARGIN], |n| {
                                [place[n][0] + NODE_W / 2, place[n][1]]
                            });
                            @let (first, second) = link_words(link);
                            @let bad = wrong(problems, "links", i);
                            a href={ "#wf-link-" (i) } data-link
                                class=[(!bad.is_empty()).then_some("wf-bad")]
                                data-from=(from.map_or(START, |_| text(link, "from")))
                                data-to=[to.map(|_| text(link, "to"))] {
                                title {
                                    "Link " (text(link, "key")) ", " (first) " " (second)
                                    @if !bad.is_empty() { ". Problem: " (bad) }
                                }
                                path.wf-edge d={ "M" (a[0]) " " (a[1]) " L" (b[0]) " " (b[1]) }
                                    marker-end="url(#wf-arrow)" {}
                                text.wf-edge-text text-anchor="middle" x=((a[0] + b[0]) / 2)
                                    y=((a[1] + b[1]) / 2) {
                                    tspan {
                                        @if !bad.is_empty() { "\u{26a0} " }
                                        (short(&first, 40))
                                    }
                                    @if !second.is_empty() {
                                        tspan x=((a[0] + b[0]) / 2) dy="14" { (short(&second, 40)) }
                                    }
                                }
                            }
                        }
                    }
                    @if started {
                        g.wf-item data-item=(START) data-x=(start[0]) data-y=(start[1])
                            data-auto={ (start_auto[0]) " " (start_auto[1]) }
                            transform={ "translate(" (start[0]) " " (start[1]) ")" }
                            tabindex="0" role="group" aria-label="Any event of the project" {
                            rect.wf-start width=(NODE_W) height=(NODE_H) rx="36" {}
                            text.wf-node-key x=(NODE_W / 2) y=(NODE_H / 2 + 5)
                                text-anchor="middle" { "Any project event" }
                        }
                    }
                    @for (i, node) in nodes.iter().enumerate() {
                        @let key = text(node, "key");
                        @let rights = node.get("rights").map_or_else(|| "read".into(), plain);
                        g.wf-item data-item=(key) data-x=(place[i][0]) data-y=(place[i][1])
                            data-auto={ (auto[i][0]) " " (auto[i][1]) }
                            transform={ "translate(" (place[i][0]) " " (place[i][1]) ")" } {
                            @let bad = wrong(problems, "nodes", i);
                            a href={ "#wf-node-" (i) } data-node=(key)
                                class=[(!bad.is_empty()).then_some("wf-bad")] {
                                title {
                                    "Node " (key) ", " (text(node, "role")) ", agent "
                                    (text(node, "agent")) ", rights " (rights)
                                    @if !bad.is_empty() { ". Problem: " (bad) }
                                }
                                rect.wf-node width=(NODE_W) height=(NODE_H) rx="12" {}
                                @if !bad.is_empty() {
                                    text.wf-bad-mark x=(NODE_W - 22) y="22" { "\u{26a0}" }
                                }
                                text.wf-node-key x="12" y="22" {
                                    (short(text(node, "role"), 24))
                                }
                                text.wf-node-agent x="12" y="42" {
                                    (short(&format!("{key} \u{b7} {}", text(node, "agent")), 30))
                                }
                                text.wf-node-agent x="12" y="60" { (short(&rights, 30)) }
                            }
                            circle.wf-handle data-handle=(key) cx=(NODE_W / 2) cy=(NODE_H) r="7" {
                                title { "Drag to another node to link" }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_link_is_said_in_plain_words() {
        let link = json!({
            "on": "issue.moved", "action": { "kind": "start_node" },
            "condition": { "all": [
                { "field": "priority", "op": "eq", "value": "high" },
                { "not": { "field": "labels", "op": "contains", "value": 3 } }
            ] },
            "requires_confirmation": true
        });
        let (first, second) = link_words(&link);
        assert_eq!(first, "card moved: start");
        assert_eq!(
            second,
            "if priority is high and not (labels contains 3), a person confirms"
        );
    }

    #[test]
    fn a_stored_position_wins_over_the_automatic_one() {
        let def = json!({
            "nodes": [{ "key": "a" }, { "key": "b" }],
            "links": [{ "key": "s", "on": "issue.created", "to": "a" }]
        });
        let layout = Layout::from([("a".to_string(), [-500, 70])]);
        let drawn = canvas(&def, &layout, &[]).into_string();
        assert!(drawn.contains("translate(-500 70)"), "{drawn}");
        assert!(drawn.contains("Any project event"), "{drawn}");
        assert!(!drawn.contains("wf-bad"), "{drawn}");
    }

    #[test]
    fn a_problem_marks_its_own_node_or_link() {
        let def = json!({
            "nodes": [{ "key": "a" }],
            "links": [{ "key": "s", "on": "issue.created", "to": "a" }]
        });
        for (path, kind) in [
            ("nodes[0].agent", "data-node"),
            ("links[0].on", "data-link"),
        ] {
            let problems = [Problem {
                path: path.into(),
                message: "broken here".into(),
            }];
            let drawn = canvas(&def, &Layout::new(), &problems).into_string();
            assert_eq!(drawn.matches("Problem: broken here").count(), 1, "{drawn}");
            assert_eq!(drawn.matches("class=\"wf-bad\"").count(), 1, "{drawn}");
            let tag = drawn
                .split('<')
                .find(|t| t.contains("class=\"wf-bad\""))
                .unwrap_or("");
            assert!(tag.contains(kind), "{tag}");
        }
    }
}
