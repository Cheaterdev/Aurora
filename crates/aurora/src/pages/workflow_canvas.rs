//! The canvas of a definition, drawn as SVG on the server: a card for each
//! step (node) where it was placed (or in rows by its distance from the links
//! that start the workflow), a pill above a step for the events that start it,
//! and an arrow with a short label for each link between steps. The script
//! moves them and routes the arrows again. It reads the draft as loose JSON, so
//! a definition with problems is still drawn.

use std::collections::BTreeMap;

use aurora_store::idea_planner;
use aurora_store::workflow_layout::{BLOCK, Layout, START};
use aurora_store::workflows::{CARD_TEAM, Problem};
use maud::{Markup, html};
use serde_json::Value;

use super::listing;
use super::workflow_ops::declares;

const NODE_W: i32 = 216;
const NODE_H: i32 = 64;
const COLUMN: i32 = 280;
// Leaves room between two rows for a trigger pill and the label of a link.
const ROW: i32 = 200;
const MARGIN: i32 = 40;
const PER_ROW: usize = 3;
/// The pill of the events that start a step sits this far above it.
const PILL_H: i32 = 52;
const PILL_UP: i32 = 96;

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
pub fn short(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_string();
    }
    let cut: String = text.chars().take(most.saturating_sub(1)).collect();
    format!("{cut}\u{2026}")
}

pub fn trigger_words(on: &str) -> &str {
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
        "initiative.completed" => "initiative completed",
        "change.revision_added" => "revision added",
        "issue.completed" => "task completed",
        "validation.requested" => "Run now",
        "issue.moving" => "card about to move",
        idea_planner::TRIGGER | idea_planner::INITIATIVE_TRIGGER => "idea approved",
        other => other,
    }
}

pub fn action_words(kind: &str) -> &str {
    match kind {
        "start_node" => "start",
        "delegate" => "hand over",
        "create_card" => "create a card",
        "comment" => "comment",
        "move" => "move the card",
        "assign" => "assign",
        "add_label" => "add a label",
        "remove_label" => "remove a label",
        "start_agent" => "start an agent",
        "ask_team" => "ask a team",
        "send_webhook" => "send a webhook",
        "run_test" => "run a test",
        "require_tests" => "require tests",
        "refuse_move" => "refuse the move",
        other => other,
    }
}

/// An action block, drawn as a card of its own: a block after another, or a
/// link with no node at either end whose action needs none.
pub fn is_block(link: &Value) -> bool {
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    !text(link, "after").is_empty()
        || (text(link, "from").is_empty()
            && text(link, "to").is_empty()
            && !matches!(kind, "" | "start_node" | "delegate"))
}

pub fn action_icon(kind: &str) -> &'static str {
    match kind {
        "start_agent" | "ask_team" => listing::ICON_BOT,
        "create_card" => listing::ICON_PLUS,
        "comment" => listing::ICON_SEND,
        "move" => listing::ICON_FLOW,
        "assign" => listing::ICON_INBOX,
        "send_webhook" => listing::ICON_HOOK,
        "run_test" | "require_tests" | "refuse_move" => listing::ICON_FLAG,
        _ => listing::ICON_WRENCH,
    }
}

/// What a block does, under its key on the card.
fn block_words(link: &Value) -> String {
    let action = link.get("action").unwrap_or(&Value::Null);
    match text(action, "kind") {
        "start_agent" if text(action, "agent") == CARD_TEAM => "start the card's team".to_string(),
        "start_agent" if !text(action, "agent").is_empty() => {
            format!("start {}", text(action, "agent"))
        }
        "ask_team" if !text(action, "agent").is_empty() => {
            format!("ask {}", text(action, "agent"))
        }
        "send_webhook" if !text(action, "webhook").is_empty() => {
            format!("send to {}", text(action, "webhook"))
        }
        "run_test" if !text(action, "definition").is_empty() => {
            format!("run {}", text(action, "definition"))
        }
        "require_tests" => match action.get("definitions") {
            Some(names @ Value::Array(list)) if !list.is_empty() => {
                format!("require {}", plain(names))
            }
            _ => "require no tests".to_string(),
        },
        kind => action_words(kind).to_string(),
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
    let op = text(condition, "op");
    let value = condition.get("value").map_or_else(String::new, plain);
    // The usual ones, as a person would say them.
    match (field, op, value.as_str()) {
        ("run_outcome", "eq", "success" | "succeeded") => return "it succeeded".into(),
        ("run_outcome", "eq", other) => return format!("it ended {}", other.replace('_', " ")),
        ("payload.intake", "eq", "entered") => return "it enters the intake".into(),
        ("payload.intake", "eq", "edited") => return "it is edited in the intake".into(),
        ("to_state_type", "eq", state) => return format!("it goes to a {state} column"),
        ("in_open_cycle", "eq", "true") => return "it is in the open cycle".into(),
        ("in_open_cycle", "eq", "false") => return "it is not in the open cycle".into(),
        ("whole_card", "eq", "true") => return "it is a top card with subtasks".into(),
        ("whole_card", "eq", "false") => return "it is not a top card with subtasks".into(),
        _ => {}
    }
    let op = match op {
        "eq" => "is",
        "ne" => "is not",
        "in" => "is one of",
        other => other,
    };
    format!("{field} {op} {value}")
}

/// A link's condition in words; empty when it always holds.
pub fn condition_of(link: &Value) -> String {
    link.get("condition")
        .map(|c| condition_words(c, 0))
        .unwrap_or_default()
}

/// A wait in seconds, short.
pub fn wait_words(seconds: i64) -> String {
    match seconds {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

fn settle(link: &Value) -> i64 {
    link.get("settle_seconds")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// The label of an arrow between two steps: what it waits for, and what it
/// does when that is not to start the next step.
fn edge_words(link: &Value) -> String {
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    let condition = condition_of(link);
    let mut words = match (text(link, "on"), condition.as_str()) {
        ("run.finished", "it succeeded") => "\u{2713} succeeded".to_string(),
        ("run.finished", "") => "when done".to_string(),
        ("run.finished", other) => other.trim_start_matches("it ").to_string(),
        (on, "") => trigger_words(on).to_string(),
        (on, other) => format!("{}, {other}", trigger_words(on)),
    };
    if !matches!(kind, "" | "start_node") {
        words = format!("{} \u{b7} {words}", action_words(kind));
    }
    if link.get("requires_confirmation") == Some(&Value::Bool(true)) {
        words.push_str(" \u{b7} ask first");
    }
    if settle(link) > 0 {
        words = format!("{words} \u{b7} wait {}", wait_words(settle(link)));
    }
    words
}

/// What a link with no step before it waits for: an event, or a block.
fn start_words(link: &Value) -> String {
    match text(link, "after") {
        "" => trigger_words(text(link, "on")).to_string(),
        after => match text(link, "branch") {
            "" => format!("after {after}"),
            end => format!("after {after}: {end}"),
        },
    }
}

/// The whole of a link, for its tooltip.
fn link_words(link: &Value) -> String {
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    let mut words = format!("{}: {}", start_words(link), action_words(kind));
    let condition = condition_of(link);
    if !condition.is_empty() {
        words = format!("{words}, if {condition}");
    }
    if link.get("requires_confirmation") == Some(&Value::Bool(true)) {
        words.push_str(", a person confirms");
    }
    words
}

/// The colour of a role, 0 to 5: the same role keeps its colour.
pub fn role_hue(role: &str) -> usize {
    let sum: i64 = role.bytes().map(i64::from).sum();
    listing::hue(sum)
}

/// The icon of a step, from the words of its role and key.
pub fn role_icon(node: &Value) -> &'static str {
    let words = format!("{} {}", text(node, "role"), text(node, "key")).to_lowercase();
    let pick = [
        ("triage", listing::ICON_INBOX),
        ("coordinat", listing::ICON_INBOX),
        ("remov", listing::ICON_TRASH),
        ("plan", listing::ICON_BRAIN),
        ("split", listing::ICON_FLOW),
        ("dispatch", listing::ICON_SEND),
        ("build", listing::ICON_WRENCH),
        ("valid", listing::ICON_CHECK_ALL),
        ("review", listing::ICON_CHECK_ALL),
        ("test", listing::ICON_EYE),
        ("doc", listing::ICON_DOC),
        ("writ", listing::ICON_DOC),
    ];
    pick.iter()
        .find(|(word, _)| words.contains(word))
        .map_or(listing::ICON_BOT, |(_, icon)| icon)
}

/// The dot grid under a drawing, for this canvas and the dependency graph's. It
/// reaches far past any drawing, so that panning never comes to its edge.
pub fn dots() -> Markup {
    html! {
        defs {
            pattern #wf-dots width="24" height="24" patternUnits="userSpaceOnUse" {
                circle.wf-dot cx="12" cy="12" r="1.2" {}
            }
        }
        rect.wf-dots x="-50000" y="-50000" width="100000" height="100000" fill="url(#wf-dots)" {}
    }
}

/// An icon inside the drawing.
pub fn glyph(class: &str, x: i32, y: i32, size: i32, path: &str) -> Markup {
    html! {
        svg class={ "icon " (class) } x=(x) y=(y) width=(size) height=(size) viewBox="0 0 24 24"
            aria-hidden="true" focusable="false" {
            path d=(path) {}
        }
    }
}

/// Each card's row: the fewest arrows from a start, unreached cards last.
fn rows(count: usize, starts: &BTreeMap<usize, Vec<usize>>, edges: &[Edge]) -> Vec<usize> {
    let mut depth: Vec<Option<usize>> = vec![None; count];
    for &to in starts.keys() {
        depth[to] = Some(0);
    }
    for step in 0..count {
        for edge in edges {
            if let Some(to) = edge.to
                && depth[edge.from] == Some(step)
                && depth[to].is_none()
            {
                depth[to] = Some(step + 1);
            }
        }
    }
    let last = depth.iter().flatten().max().map_or(0, |d| d + 1);
    let depth: Vec<usize> = depth.into_iter().map(|d| d.unwrap_or(last)).collect();
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&i| depth[i]);
    // A crowded depth takes more than one row.
    let mut row = vec![0; count];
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

/// The automatic position of each card.
fn automatic(rows: Vec<usize>) -> Vec<[i32; 2]> {
    let mut taken: BTreeMap<usize, i32> = BTreeMap::new();
    rows.into_iter()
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

/// What a card stands for: a step of `nodes`, or an action block of `links`.
struct Card {
    /// The node's key, or [`BLOCK`] and the link's: the key of its position.
    id: String,
    block: Option<usize>,
}

/// An arrow of the link `link`, from a card to another or nowhere.
struct Edge {
    link: usize,
    from: usize,
    to: Option<usize>,
}

/// Where everything is drawn.
struct Plan<'a> {
    nodes: &'a [Value],
    links: &'a [Value],
    /// The steps first, in the order of the nodes, then the blocks.
    cards: Vec<Card>,
    edges: Vec<Edge>,
    auto: Vec<[i32; 2]>,
    place: Vec<[i32; 2]>,
    /// The links that start a card, by the card; those that start none.
    starts: BTreeMap<usize, Vec<usize>>,
    loose: Vec<usize>,
}

fn plan<'a>(def: &'a Value, layout: &Layout) -> Plan<'a> {
    let nodes = items(def, "nodes");
    let links = items(def, "links");
    let mut cards: Vec<Card> = nodes
        .iter()
        .map(|n| Card {
            id: text(n, "key").to_string(),
            block: None,
        })
        .collect();
    cards.extend(
        links
            .iter()
            .enumerate()
            .filter(|(_, l)| is_block(l))
            .map(|(i, l)| Card {
                id: format!("{BLOCK}{}", text(l, "key")),
                block: Some(i),
            }),
    );
    let index: BTreeMap<&str, usize> = cards
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id.as_str(), i))
        .collect();
    let at = |id: &str| index.get(id).copied();
    let mut starts: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut edges = Vec::new();
    let mut loose = Vec::new();
    for (i, link) in links.iter().enumerate() {
        let (from, to, after) = (text(link, "from"), text(link, "to"), text(link, "after"));
        if is_block(link) {
            let own = at(&format!("{BLOCK}{}", text(link, "key")));
            let before = at(&format!("{BLOCK}{after}"));
            match (own, before) {
                (Some(to), Some(from)) => edges.push(Edge {
                    link: i,
                    from,
                    to: Some(to),
                }),
                // An event starts it, or `after` still names nothing.
                (Some(own), None) => starts.entry(own).or_default().push(i),
                (None, _) => {}
            }
        } else if from.is_empty() {
            match at(to) {
                Some(to) => starts.entry(to).or_default().push(i),
                None => loose.push(i),
            }
        } else if let Some(from) = at(from) {
            edges.push(Edge {
                link: i,
                from,
                to: at(to),
            });
        }
    }
    let auto = automatic(rows(cards.len(), &starts, &edges));
    let place = cards
        .iter()
        .zip(&auto)
        .map(|(card, auto)| *layout.get(&card.id).unwrap_or(auto))
        .collect();
    Plan {
        nodes,
        links,
        cards,
        edges,
        auto,
        place,
        starts,
        loose,
    }
}

/// The pill of the events in `own`, at the top left of its group.
fn pill(links: &[Value], own: &[usize], problems: &[Problem], to: Option<&str>) -> Markup {
    let first = own.first().and_then(|&i| links.get(i).map(|l| (i, l)));
    let wait = own.iter().map(|&i| settle(&links[i])).max().unwrap_or(0);
    let starts = to.map_or_else(String::new, |to| format!(", starts {to}"));
    html! {
        rect.wf-pill width=(NODE_W) height=(PILL_H) rx=(PILL_H / 2) {}
        circle.wf-zap cx="26" cy="26" r="16" {}
        (glyph("wf-zap-i", 17, 17, 18, listing::ICON_ZAP))
        @if let (Some((i, link)), 1) = (first, own.len()) {
            @let bad = wrong(problems, "links", i);
            @let condition = condition_of(link);
            a href={ "#wf-link-" (i) } data-trigger=(text(link, "key"))
                class=[(!bad.is_empty()).then_some("wf-bad")] {
                title {
                    "Trigger " (text(link, "key")) ", " (link_words(link)) (starts)
                    @if !bad.is_empty() { ". Problem: " (bad) }
                }
                rect.wf-pill-hit width=(NODE_W) height=(PILL_H) rx=(PILL_H / 2) {}
                text.wf-pill-title x="50" y=(if condition.is_empty() && wait == 0 { 31 } else { 23 }) {
                    @if !bad.is_empty() { "\u{26a0} " }
                    (short(&capital(&start_words(link)), 22))
                }
                @let under = match (condition.is_empty(), wait) {
                    (true, 0) => String::new(),
                    (true, w) => format!("wait {}", wait_words(w)),
                    (false, 0) => condition,
                    (false, w) => format!("{condition} \u{b7} wait {}", wait_words(w)),
                };
                @if !under.is_empty() {
                    text.wf-pill-sub x="50" y="39" { (short(&under, 26)) }
                }
            }
        } @else if let Some((i, link)) = first {
            // The pill opens the first of its links; each chip opens its own.
            a href={ "#wf-link-" (i) } data-trigger=(text(link, "key")) {
                title { "Triggers of " (to.unwrap_or("no step")) }
                rect.wf-pill-hit width=(NODE_W) height=(PILL_H) rx=(PILL_H / 2) {}
                text.wf-pill-title x="50" y="22" {
                    "Starts on"
                    @if wait > 0 { tspan.wf-pill-sub dx="6" { "\u{b7} wait " (wait_words(wait)) } }
                }
            }
            @for (i, x, words, width) in chips(links, own) {
                @let link = &links[i];
                @let bad = wrong(problems, "links", i);
                a href={ "#wf-link-" (i) } data-trigger=(text(link, "key"))
                    class=[(!bad.is_empty()).then_some("wf-bad")]
                    transform={ "translate(" (x) " 29)" } {
                    title {
                        "Trigger " (text(link, "key")) ", " (link_words(link)) (starts)
                        @if !bad.is_empty() { ". Problem: " (bad) }
                    }
                    rect.wf-chip width=(width) height="17" rx="8.5" {}
                    text.wf-chip-text x=(width / 2) y="12.5" text-anchor="middle" { (words) }
                }
            }
        }
    }
}

/// The chips that fit in a pill: the link, where it starts, its words and width.
fn chips<'a>(links: &'a [Value], own: &[usize]) -> Vec<(usize, i32, &'a str, i32)> {
    let mut x = 50;
    let mut out = Vec::new();
    for &i in own {
        let words = match text(&links[i], "after") {
            "" => trigger_words(text(&links[i], "on")).trim_start_matches("card "),
            _ => match text(&links[i], "branch") {
                "pass" => "pass",
                "fail" => "fail",
                _ => "then",
            },
        };
        let width = chip_width(words);
        if x + width > NODE_W - 8 {
            break;
        }
        out.push((i, x, words, width));
        x += width + 4;
    }
    out
}

fn chip_width(words: &str) -> i32 {
    i32::try_from(words.chars().count()).unwrap_or(20) * 11 / 2 + 12
}

pub fn capital(words: &str) -> String {
    let mut chars = words.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// An action block's card, with the pill of its event above it. `data-node`
/// lets the script link and select it as it does a step.
fn block_card(p: &Plan<'_>, i: usize, at: usize, card: &Card, problems: &[Problem]) -> Markup {
    let link = &p.links[at];
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    let key = text(link, "key");
    let bad = wrong(problems, "links", at);
    let own = p.starts.get(&i);
    html! {
        g.wf-item data-item=(card.id) data-x=(p.place[i][0]) data-y=(p.place[i][1])
            data-auto={ (p.auto[i][0]) " " (p.auto[i][1]) }
            data-top=(if own.is_some() { PILL_UP } else { 0 })
            transform={ "translate(" (p.place[i][0]) " " (p.place[i][1]) ")" } {
            @if let Some(own) = own {
                g.wf-trig transform={ "translate(0 " (-PILL_UP) ")" } {
                    (pill(p.links, own, problems, Some(key)))
                    path.wf-edge.wf-trig-edge d={ "M" (NODE_W / 2) " " (PILL_H) " L" (NODE_W / 2) " " (PILL_UP - 2) }
                        marker-end="url(#wf-arrow)" {}
                }
            }
            a href={ "#wf-link-" (at) } data-node=(card.id)
                class=[(!bad.is_empty()).then_some("wf-bad")] {
                title {
                    "Block " (key) ", " (block_words(link))
                    @if !bad.is_empty() { ". Problem: " (bad) }
                }
                rect.wf-node width=(NODE_W) height=(NODE_H) rx="12" {}
                g.wf-hue data-hue=(role_hue(kind)) {
                    rect.wf-tile x="12" y="12" width="40" height="40" rx="10" {}
                    (glyph("wf-tile-i", 22, 22, 20, action_icon(kind)))
                }
                text.wf-node-key x="64" y="28" { (short(key, 18)) }
                text.wf-node-agent x="64" y="47" { (short(&block_words(link), 22)) }
                @if !bad.is_empty() {
                    g.wf-badge transform={ "translate(" (NODE_W - 8) " -6)" } {
                        circle r="10" {}
                        text y="4" text-anchor="middle" { "!" }
                    }
                }
            }
            @if !declares(link) {
                (ends(&card.id, "Drag to another action to run it next"))
            }
        }
    }
}

/// The two ends of a card: where a link to it arrives, shown while one is being
/// drawn, and the handle a new link is dragged from. A card without them takes
/// no part in links.
fn ends(id: &str, hint: &str) -> Markup {
    html! {
        circle.wf-in cx=(NODE_W / 2) cy="0" r="6" {}
        g data-handle=(id) {
            title { (hint) }
            circle.wf-handle-hit cx=(NODE_W / 2) cy=(NODE_H) r="14" {}
            circle.wf-handle cx=(NODE_W / 2) cy=(NODE_H) r="6" {}
        }
    }
}

pub fn canvas(def: &Value, layout: &Layout, problems: &[Problem]) -> Markup {
    let p = plan(def, layout);
    let start_auto = [MARGIN, MARGIN];
    let start = *layout.get(START).unwrap_or(&start_auto);
    let loose = !p.loose.is_empty();
    // A step with a pill reaches up to it.
    let top_of = |i: usize| {
        p.place[i][1]
            - if p.starts.contains_key(&i) {
                PILL_UP
            } else {
                0
            }
    };
    let tops = (0..p.cards.len())
        .map(top_of)
        .chain(loose.then_some(start[1]));
    let lefts = p
        .place
        .iter()
        .map(|q| q[0])
        .chain(loose.then_some(start[0]));
    let rights = p
        .place
        .iter()
        .map(|q| q[0])
        .chain(loose.then_some(start[0]));
    let bottoms = p
        .place
        .iter()
        .map(|q| q[1])
        .chain(loose.then_some(start[1]));
    let left = lefts.min().unwrap_or(0) - MARGIN;
    let top = tops.min().unwrap_or(0) - MARGIN;
    let right = rights.max().unwrap_or(0) + NODE_W + 3 * MARGIN;
    let bottom = bottoms.max().unwrap_or(0) + NODE_H + 2 * MARGIN;
    let (width, height) = (right - left, bottom - top);
    html! {
        div.wf-canvas.surface-canvas data-wf-canvas {
            @if p.cards.is_empty() {
                div.wf-none {
                    p { strong { "Nothing here yet." } }
                    p {
                        "For a rule that needs no agent, pick Action above: it has its own event. \
                         For work by an agent, add a Step, then a Trigger that starts it."
                    }
                }
            } @else {
                svg viewBox={ (left) " " (top) " " (width) " " (height) } width=(width)
                    height=(height) tabindex="0" role="group"
                    aria-label="Steps and links of the workflow" {
                    defs {
                        marker #wf-arrow viewBox="0 0 10 10" refX="8" refY="5" markerWidth="7"
                            markerHeight="7" orient="auto-start-reverse" {
                            path.wf-head d="M0 1 L9 5 L0 9 z" {}
                        }
                    }
                    (dots())
                    @for edge in &p.edges {
                        @let (i, from, to) = (edge.link, edge.from, edge.to);
                        @let link = &p.links[i];
                        @let a = [p.place[from][0] + NODE_W / 2, p.place[from][1] + NODE_H];
                        @let b = to.map_or([a[0], a[1] + MARGIN], |n| {
                            [p.place[n][0] + NODE_W / 2, p.place[n][1]]
                        });
                        @let words = short(&edge_words(link), 34);
                        @let bad = wrong(problems, "links", i);
                        @let (x, y) = ((a[0] + b[0]) / 2, (a[1] + b[1]) / 2);
                        @let chip = chip_width(&words);
                        a href={ "#wf-link-" (i) } data-link
                            class=[(!bad.is_empty()).then_some("wf-bad")]
                            data-from=(p.cards[from].id)
                            data-to=[to.map(|n| p.cards[n].id.as_str())] {
                            title {
                                "Link " (text(link, "key")) ", " (link_words(link))
                                @if !bad.is_empty() { ". Problem: " (bad) }
                            }
                            path.wf-edge-hit d={ "M" (a[0]) " " (a[1]) " L" (b[0]) " " (b[1]) } {}
                            path.wf-edge d={ "M" (a[0]) " " (a[1]) " L" (b[0]) " " (b[1]) }
                                marker-end="url(#wf-arrow)" {}
                            rect.wf-edge-chip x=(x - chip / 2) y=(y - 11) width=(chip) height="22"
                                rx="11" {}
                            text.wf-edge-text text-anchor="middle" x=(x) y=(y + 4) {
                                @if !bad.is_empty() { "\u{26a0} " }
                                (words)
                            }
                        }
                    }
                    @if loose {
                        g.wf-item.wf-start data-item=(START) data-x=(start[0]) data-y=(start[1])
                            data-auto={ (start_auto[0]) " " (start_auto[1]) } data-top="0"
                            transform={ "translate(" (start[0]) " " (start[1]) ")" }
                            tabindex="0" role="group" aria-label="Events that start no step" {
                            (pill(p.links, &p.loose, problems, None))
                        }
                    }
                    @for (i, node) in p.nodes.iter().enumerate() {
                        @let key = text(node, "key");
                        @let agent = text(node, "agent");
                        @let bad = wrong(problems, "nodes", i);
                        @let own = p.starts.get(&i);
                        g.wf-item data-item=(key) data-x=(p.place[i][0]) data-y=(p.place[i][1])
                            data-auto={ (p.auto[i][0]) " " (p.auto[i][1]) }
                            data-top=(if own.is_some() { PILL_UP } else { 0 })
                            transform={ "translate(" (p.place[i][0]) " " (p.place[i][1]) ")" } {
                            @if let Some(own) = own {
                                g.wf-trig transform={ "translate(0 " (-PILL_UP) ")" } {
                                    (pill(p.links, own, problems, Some(key)))
                                    path.wf-edge.wf-trig-edge d={ "M" (NODE_W / 2) " " (PILL_H) " L" (NODE_W / 2) " " (PILL_UP - 2) }
                                        marker-end="url(#wf-arrow)" {}
                                }
                            }
                            a href={ "#wf-node-" (i) } data-node=(key)
                                class=[(!bad.is_empty()).then_some("wf-bad")] {
                                title {
                                    "Step " (key) ", " (text(node, "role")) ", agent "
                                    (if agent.is_empty() { "none yet" } else { agent })
                                    @if !bad.is_empty() { ". Problem: " (bad) }
                                }
                                rect.wf-node width=(NODE_W) height=(NODE_H) rx="12" {}
                                g.wf-hue data-hue=(role_hue(text(node, "role"))) {
                                    rect.wf-tile x="12" y="12" width="40" height="40" rx="10" {}
                                    (glyph("wf-tile-i", 22, 22, 20, role_icon(node)))
                                }
                                text.wf-node-key x="64" y="28" { (short(key, 18)) }
                                @if agent.is_empty() {
                                    circle.wf-av.wf-av-none cx="71" cy="43" r="7" {}
                                    text.wf-node-agent.wf-none-yet x="83" y="47" { "No agent yet" }
                                } @else {
                                    circle.wf-av cx="71" cy="43" r="7" {}
                                    (glyph("wf-av-i", 66, 38, 10, listing::ICON_BOT))
                                    text.wf-node-agent x="83" y="47" { (short(agent, 20)) }
                                }
                                @if !bad.is_empty() {
                                    g.wf-badge transform={ "translate(" (NODE_W - 8) " -6)" } {
                                        circle r="10" {}
                                        text y="4" text-anchor="middle" { "!" }
                                    }
                                }
                            }
                            (ends(key, "Drag to another step to link"))
                        }
                    }
                    @for (i, card) in p.cards.iter().enumerate() {
                        @if let Some(at) = card.block {
                            (block_card(&p, i, at, card, problems))
                        }
                    }
                }
            }
        }
    }
}

/// A small picture of a workflow for the list: its steps, their triggers and
/// the links between them.
pub fn thumbnail(def: &Value, layout: &Layout) -> Markup {
    let p = plan(def, layout);
    let (box_w, box_h) = (220.0_f64, 100.0_f64);
    let xs = || p.place.iter().map(|q| f64::from(q[0]));
    let tops = (0..p.cards.len()).map(|i| {
        f64::from(
            p.place[i][1]
                - if p.starts.contains_key(&i) {
                    PILL_UP
                } else {
                    0
                },
        )
    });
    let left = xs().fold(f64::MAX, f64::min);
    let right = xs().fold(f64::MIN, f64::max) + f64::from(NODE_W);
    let top = tops.fold(f64::MAX, f64::min);
    let bottom = p
        .place
        .iter()
        .map(|q| f64::from(q[1]))
        .fold(f64::MIN, f64::max)
        + f64::from(NODE_H);
    let scale = ((box_w - 16.0) / (right - left))
        .min((box_h - 16.0) / (bottom - top))
        .min(0.3);
    let dx = (box_w - (right - left) * scale) / 2.0 - left * scale;
    let dy = (box_h - (bottom - top) * scale) / 2.0 - top * scale;
    let at = |q: [i32; 2]| (f64::from(q[0]) * scale + dx, f64::from(q[1]) * scale + dy);
    let (w, h) = (f64::from(NODE_W) * scale, f64::from(NODE_H) * scale);
    html! {
        svg.wf-thumb-art viewBox="0 0 220 100" aria-hidden="true" focusable="false" {
            @if !p.cards.is_empty() {
                @for edge in &p.edges {
                    @if let Some(b) = edge.to {
                        @let (ax, ay) = at(p.place[edge.from]);
                        @let (bx, by) = at(p.place[b]);
                        path d={
                            "M" (fmt(ax + w / 2.0)) " " (fmt(ay + h)) " L" (fmt(bx + w / 2.0)) " " (fmt(by))
                        } {}
                    }
                }
                @for (i, card) in p.cards.iter().enumerate() {
                    @let (x, y) = at(p.place[i]);
                    @if p.starts.contains_key(&i) {
                        @let up = f64::from(PILL_UP) * scale;
                        @let pill = f64::from(PILL_H) * scale;
                        path d={ "M" (fmt(x + w / 2.0)) " " (fmt(y - up + pill)) " L" (fmt(x + w / 2.0)) " " (fmt(y)) } {}
                        rect.wf-thumb-pill x=(fmt(x + w * 0.2)) y=(fmt(y - up)) width=(fmt(w * 0.6))
                            height=(fmt(pill)) rx=(fmt(pill / 2.0)) {}
                    }
                    rect.wf-thumb-node.wf-hue data-hue=(card_hue(&p, card)) x=(fmt(x)) y=(fmt(y))
                        width=(fmt(w)) height=(fmt(h)) rx=(fmt(h / 4.0)) {}
                }
            }
        }
    }
}

/// A small picture of a template, first step on the left. A step stands beside
/// the one that leads to it.
pub fn strip(def: &Value) -> Markup {
    let p = plan(def, &Layout::default());
    let column = rows(p.cards.len(), &p.starts, &p.edges);
    let mut order: Vec<usize> = (0..p.cards.len()).collect();
    order.sort_by_key(|&i| column[i]);
    let mut lane = vec![0_usize; p.cards.len()];
    for (at, &i) in order.iter().enumerate() {
        let free = |wanted: usize| {
            !order[..at]
                .iter()
                .any(|&j| column[j] == column[i] && lane[j] == wanted)
        };
        let beside = p
            .edges
            .iter()
            .filter(|e| e.to == Some(i))
            .map(|e| e.from)
            .find(|&from| column[from] < column[i])
            .map(|from| lane[from]);
        lane[i] = beside
            .filter(|&wanted| free(wanted))
            .or_else(|| (0..).find(|&wanted| free(wanted)))
            .unwrap_or_default();
    }
    let columns = column.iter().max().map_or(1, |c| c + 1) as f64;
    let lanes = lane.iter().max().map_or(1, |l| l + 1) as f64;
    let (box_w, box_h, gap) = (220.0_f64, 100.0_f64, 10.0_f64);
    let w = ((box_w - 16.0 - (columns - 1.0) * gap) / columns).clamp(4.0, 44.0);
    let pitch = ((box_h - 8.0) / lanes).min(30.0);
    let h = 12.0_f64.min(pitch * 0.45);
    let left = (box_w - columns * w - (columns - 1.0) * gap) / 2.0;
    let top = (box_h - lanes * pitch) / 2.0;
    let at = |i: usize| {
        (
            left + column[i] as f64 * (w + gap),
            top + lane[i] as f64 * pitch + pitch - h - 2.0,
        )
    };
    html! {
        svg.wf-thumb-art viewBox="0 0 220 100" aria-hidden="true" focusable="false" {
            @for edge in &p.edges {
                @if let Some(b) = edge.to {
                    @if column[edge.from] < column[b] {
                        @let ((ax, ay), (bx, by)) = (at(edge.from), at(b));
                        path d={
                            "M" (fmt(ax + w)) " " (fmt(ay + h / 2.0)) " L" (fmt(bx)) " " (fmt(by + h / 2.0))
                        } {}
                    }
                }
            }
            @for (i, card) in p.cards.iter().enumerate() {
                @let (x, y) = at(i);
                @if p.starts.contains_key(&i) {
                    path d={ "M" (fmt(x + w / 2.0)) " " (fmt(y - h * 0.5)) " V" (fmt(y)) } {}
                    rect.wf-thumb-pill x=(fmt(x + w * 0.2)) y=(fmt(y - h * 0.9)) width=(fmt(w * 0.6))
                        height=(fmt(h * 0.45)) rx=(fmt(h * 0.22)) {}
                }
                rect.wf-thumb-node.wf-hue data-hue=(card_hue(&p, card)) x=(fmt(x)) y=(fmt(y))
                    width=(fmt(w)) height=(fmt(h)) rx=(fmt(h / 3.5)) {}
            }
        }
    }
}

fn card_hue(p: &Plan<'_>, card: &Card) -> usize {
    match card.block {
        Some(at) => role_hue(p.links[at].get("action").map_or("", |a| text(a, "kind"))),
        None => p
            .nodes
            .iter()
            .find(|n| text(n, "key") == card.id)
            .map_or(0, |n| role_hue(text(n, "role"))),
    }
}

fn fmt(n: f64) -> String {
    format!("{n:.1}")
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
        assert_eq!(
            link_words(&link),
            "card moved: start, if priority is high and not (labels contains 3), a person confirms"
        );
        let done = json!({
            "on": "run.finished", "action": { "kind": "start_node" },
            "condition": { "field": "run_outcome", "op": "eq", "value": "success" },
            "settle_seconds": 120
        });
        assert_eq!(edge_words(&done), "\u{2713} succeeded \u{b7} wait 2 min");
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
        assert!(drawn.contains("Card created"), "{drawn}");
        assert!(!drawn.contains("Events that start no step"), "{drawn}");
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
            ("links[0].on", "data-trigger"),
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

    #[test]
    fn a_thumbnail_draws_every_step() {
        let def = json!({
            "nodes": [{ "key": "a", "role": "Planner" }, { "key": "b" }],
            "links": [
                { "key": "s", "on": "issue.created", "to": "a" },
                { "key": "t", "from": "a", "on": "run.finished", "to": "b" }
            ]
        });
        let drawn = thumbnail(&def, &Layout::new()).into_string();
        assert_eq!(drawn.matches("wf-thumb-node").count(), 2, "{drawn}");
        assert_eq!(drawn.matches("wf-thumb-pill").count(), 1, "{drawn}");
    }
}
