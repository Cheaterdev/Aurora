//! The picture of a definition: nodes in rows by their distance from the links
//! that start the workflow, drawn as SVG on the server. It reads the draft as
//! loose JSON, so a definition with problems is still drawn.

use std::collections::BTreeMap;

use maud::{Markup, html};
use serde_json::Value;

const NODE_W: i64 = 150;
const NODE_H: i64 = 48;
const GAP_X: i64 = 20;
const ROW: i64 = 112;
const TOP: i64 = 56;
const PER_ROW: usize = 2;
/// Room right of the nodes for links that go back or skip rows.
const SIDE: i64 = 150;

pub fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// A label that fits in a node box.
fn short(text: &str) -> String {
    if text.chars().count() <= 20 {
        return text.to_string();
    }
    let cut: String = text.chars().take(19).collect();
    format!("{cut}\u{2026}")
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

pub fn canvas(def: &Value) -> Markup {
    let nodes = items(def, "nodes");
    let links = items(def, "links");
    let index: BTreeMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (text(n, "key"), i))
        .collect();
    let row = rows(nodes, links, &index);
    let mut place = Vec::with_capacity(nodes.len());
    let mut taken: BTreeMap<usize, i64> = BTreeMap::new();
    for &r in &row {
        let column = taken.entry(r).or_insert(0);
        let y = TOP + ROW * i64::try_from(r).unwrap_or(0);
        place.push((GAP_X + *column * (NODE_W + GAP_X), y));
        *column += 1;
    }
    let columns = taken.values().copied().max().unwrap_or(1);
    let nodes_w = GAP_X + columns * (NODE_W + GAP_X);
    let width = nodes_w + SIDE;
    let height = place.iter().map(|p| p.1).max().unwrap_or(TOP) + NODE_H + 24;
    let mut starts: BTreeMap<usize, i64> = BTreeMap::new();
    let mut bends = 0;
    let edges: Vec<(usize, &Value, String, i64, i64)> = links
        .iter()
        .enumerate()
        .filter_map(|(i, link)| {
            let from = index.get(text(link, "from")).copied();
            let to = index.get(text(link, "to")).copied();
            let (path, x, y) = match (from, to) {
                (Some(a), Some(b)) if row[b] == row[a] + 1 => {
                    let (ax, ay) = (place[a].0 + NODE_W / 2, place[a].1 + NODE_H);
                    let (bx, by) = (place[b].0 + NODE_W / 2, place[b].1);
                    let path = format!("M{ax} {ay} L{bx} {by}");
                    (path, (ax + bx) / 2 + 6, (ay + by) / 2 + 4)
                }
                (Some(a), Some(b)) => {
                    bends += 1;
                    let out = nodes_w + 20 + (bends % 4) * 24;
                    let (ax, ay) = (place[a].0 + NODE_W, place[a].1 + NODE_H / 3);
                    let (bx, by) = (place[b].0 + NODE_W, place[b].1 + NODE_H * 2 / 3);
                    let path = format!("M{ax} {ay} C{out} {ay} {out} {by} {bx} {by}");
                    (path, nodes_w + 4, (ay + by) / 2 + (bends % 3) * 14)
                }
                // A start: any event of the project leads to the node.
                (None, Some(b)) => {
                    let n = starts.entry(b).or_insert(0);
                    let (bx, by) = (place[b].0 + 20 + *n * 24, place[b].1);
                    let y = by - 34 + *n * 13;
                    *n += 1;
                    let path = format!("M{bx} {} L{bx} {by}", by - 30);
                    (path, bx + 6, y)
                }
                // An action on the card that leads to no node.
                (Some(a), None) => {
                    let (ax, ay) = (place[a].0 + NODE_W - 20, place[a].1 + NODE_H);
                    let path = format!("M{ax} {ay} l16 22");
                    (path, ax + 20, ay + 28)
                }
                (None, None) => return None,
            };
            Some((i, link, path, x, y))
        })
        .collect();
    html! {
        div.wf-canvas {
            @if nodes.is_empty() {
                p.empty { "No nodes yet." }
            } @else {
                svg viewBox={ "0 0 " (width) " " (height) } width=(width) height=(height)
                    role="group" aria-label="Nodes and links of the workflow" {
                    defs {
                        marker #wf-arrow viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7"
                            markerHeight="7" orient="auto-start-reverse" {
                            path.wf-head d="M0 0 L10 5 L0 10 z" {}
                        }
                    }
                    @for (i, link, path, x, y) in &edges {
                        a href={ "#wf-link-" (i) } {
                            title {
                                "Link " (text(link, "key")) " on " (text(link, "on")) ": "
                                (link.get("action").map_or("", |a| text(a, "kind")))
                            }
                            path.wf-edge d=(path) marker-end="url(#wf-arrow)" {}
                            text.wf-edge-text x=(x) y=(y) { (short(text(link, "key"))) }
                        }
                    }
                    @for (i, node) in nodes.iter().enumerate() {
                        a href={ "#wf-node-" (i) } data-node=(text(node, "key")) {
                            title { "Node " (text(node, "key")) ", agent " (text(node, "agent")) }
                            rect.wf-node x=(place[i].0) y=(place[i].1) width=(NODE_W)
                                height=(NODE_H) rx="8" {}
                            text.wf-node-key x=(place[i].0 + 10) y=(place[i].1 + 20) {
                                (short(text(node, "key")))
                            }
                            text.wf-node-agent x=(place[i].0 + 10) y=(place[i].1 + 38) {
                                (short(text(node, "agent")))
                            }
                        }
                    }
                }
            }
        }
    }
}
