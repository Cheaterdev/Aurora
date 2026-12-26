//! Changes of a draft that are not the value of one field: adding, moving and
//! deleting nodes and links, and carrying a renamed key to what names it. Like
//! the rest of the editor they work on loose JSON, so that a definition with
//! problems can still be corrected.

use std::collections::{BTreeMap, HashMap};

use aurora_store::initiatives::COMPLETED_KIND as COMPLETED;
use aurora_store::workflow_layout::BLOCK;
use serde_json::{Value, json};

use super::workflow_canvas::{is_block, items, text};
use super::workflow_fields::{Choices, is_planner, is_planning};

fn count(list: &[Value], key: &str) -> usize {
    list.iter().filter(|item| text(item, "key") == key).count()
}

/// `wanted`, or the first of `wanted-2`, `wanted-3`, … that no item has.
fn unused(list: &[Value], wanted: &str) -> String {
    if count(list, wanted) == 0 {
        return wanted.to_string();
    }
    (2..)
        .map(|n| format!("{wanted}-{n}"))
        .find(|key| count(list, key) == 0)
        .unwrap_or_default()
}

/// The list `key` of the draft, made when it is missing.
fn list<'a>(def: &'a mut Value, key: &str) -> Option<&'a mut Vec<Value>> {
    def.as_object_mut()?
        .entry(key)
        .or_insert_with(|| json!([]))
        .as_array_mut()
}

fn add_node(def: &mut Value, sent: &HashMap<String, String>, agents: &[String]) -> bool {
    let Some(nodes) = list(def, "nodes") else {
        return false;
    };
    let wanted = sent.get("new.node").map_or("", |k| k.trim());
    let key = unused(nodes, if wanted.is_empty() { "node" } else { wanted });
    // The palette names an agent; otherwise the first one offered.
    let agent = sent
        .get("new.agent")
        .filter(|name| agents.contains(name))
        .or_else(|| agents.first())
        .map_or("", String::as_str);
    nodes.push(json!({ "key": key, "role": "Worker", "agent": agent, "rights": ["read"] }));
    true
}

fn add_link(def: &mut Value, sent: &HashMap<String, String>) -> bool {
    let of = |name: &str| sent.get(name).map_or("", String::as_str);
    let (from, to, on) = (of("new.from"), of("new.to"), of("new.on"));
    if from.is_empty() && to.is_empty() {
        return false;
    }
    match (from.strip_prefix(BLOCK), to.strip_prefix(BLOCK)) {
        (Some(first), Some(then)) => return chain(def, first, then),
        (None, None) => {}
        // A step and a block do not link.
        _ => return false,
    }
    let Some(links) = list(def, "links") else {
        return false;
    };
    let usual = if from.is_empty() {
        "issue.created"
    } else {
        "run.finished"
    };
    let mut link = json!({
        "key": unused(links, "link"),
        "on": if on.is_empty() { usual } else { on },
        "action": { "kind": "start_node" },
    });
    for (side, node) in [("from", from), ("to", to)] {
        if !node.is_empty() {
            link[side] = Value::from(node);
        }
    }
    links.push(link);
    true
}

/// A block which is read where its rule applies: it neither follows a block
/// nor is followed.
pub fn declares(link: &Value) -> bool {
    matches!(
        link["action"]["kind"].as_str(),
        Some("require_tests" | "refuse_move")
    )
}

/// Makes the block `then` follow the block `first` instead of its event.
fn chain(def: &mut Value, first: &str, then: &str) -> bool {
    if first == then {
        return false;
    }
    // A block after a test takes the pass side, or else the fail side.
    let links = items(def, "links");
    let tests = links
        .iter()
        .any(|l| text(l, "key") == first && l["action"]["kind"] == "run_test");
    let passes_taken = links
        .iter()
        .any(|l| text(l, "after") == first && text(l, "key") != then && l["branch"] == "pass");
    let declares = links
        .iter()
        .any(|l| (text(l, "key") == first || text(l, "key") == then) && declares(l));
    if declares {
        return false;
    }
    let link = def
        .get_mut("links")
        .and_then(Value::as_array_mut)
        .and_then(|links| links.iter_mut().find(|l| text(l, "key") == then))
        .filter(|l| is_block(l));
    let Some(link) = link.and_then(Value::as_object_mut) else {
        return false;
    };
    for key in ["on", "condition", "from", "to", "branch"] {
        link.remove(key);
    }
    link.insert("after".into(), Value::from(first));
    if tests {
        let side = if passes_taken { "fail" } else { "pass" };
        link.insert("branch".into(), Value::from(side));
    }
    true
}

/// What a new action of `kind` holds; the lists' first entry stands where one
/// has to be picked.
pub fn default_action(kind: &str, choices: &Choices) -> Value {
    let first = |list: &[(i64, String)]| list.first().map_or(0, |(id, _)| *id);
    match kind {
        "create_card" => {
            json!({ "kind": kind, "title": "", "column_id": first(&choices.columns) })
        }
        "comment" => json!({ "kind": kind, "text": "" }),
        "move" => json!({ "kind": kind, "column_id": first(&choices.columns) }),
        "assign" => json!({ "kind": kind, "assignee_id": null }),
        "add_label" | "remove_label" => {
            json!({ "kind": kind, "label_id": first(&choices.labels) })
        }
        "start_agent" => {
            json!({ "kind": kind, "agent": choices.agents.first().map_or("", String::as_str) })
        }
        "send_webhook" => {
            json!({ "kind": kind, "webhook": choices.webhooks.first().map_or("", String::as_str) })
        }
        "run_test" => {
            json!({ "kind": kind, "definition": choices.tests.first().map_or("", String::as_str) })
        }
        "require_tests" => {
            let tests: Vec<&String> = choices.tests.iter().take(1).collect();
            json!({ "kind": kind, "definitions": tests })
        }
        "refuse_move" => json!({ "kind": kind, "message": "" }),
        _ => json!({ "kind": kind }),
    }
}

/// The kinds under their headings, in the order the menu and a block's own
/// choice show them.
pub const BLOCK_GROUPS: [(&str, &[&str]); 4] = [
    (
        "Card actions",
        &[
            "move",
            "create_card",
            "comment",
            "assign",
            "add_label",
            "remove_label",
            "refuse_move",
        ],
    ),
    ("Agent actions", &["start_agent"]),
    ("Hook actions", &["send_webhook"]),
    ("Other actions", &["run_test", "require_tests"]),
];

/// The kinds a block can do.
pub const BLOCK_KINDS: [&str; 11] = [
    "move",
    "comment",
    "create_card",
    "assign",
    "add_label",
    "remove_label",
    "start_agent",
    "send_webhook",
    "run_test",
    "require_tests",
    "refuse_move",
];

fn add_block(def: &mut Value, kind: &str, choices: &Choices) -> bool {
    if !BLOCK_KINDS.contains(&kind) {
        return false;
    }
    let Some(links) = list(def, "links") else {
        return false;
    };
    let key = unused(links, &kind.replace('_', "-"));
    let on = match kind {
        "require_tests" => "change.revision_added",
        "refuse_move" => "issue.moving",
        _ => "issue.moved",
    };
    links.push(json!({ "key": key, "on": on, "action": default_action(kind, choices) }));
    true
}

/// A link from the event `on` to the step `new.to`, or to the first step.
fn add_trigger(def: &mut Value, on: &str, sent: &HashMap<String, String>) -> bool {
    let wanted = sent.get("new.to").map_or("", String::as_str);
    let nodes = items(def, "nodes");
    // Only a planning step can wait for an approved idea.
    let fits = |n: &&Value| !is_planning(on) || is_planner(n);
    let Some(node) = nodes
        .iter()
        .filter(fits)
        .find(|n| text(n, "key") == wanted)
        .or_else(|| nodes.iter().find(fits))
    else {
        return false;
    };
    let to = text(node, "key").to_string();
    let mut asked = sent.clone();
    asked.insert("new.from".into(), String::new());
    asked.insert("new.to".into(), to);
    asked.insert("new.on".into(), on.to_string());
    if !add_link(def, &asked) {
        return false;
    }
    // A completed initiative has no card, so its link makes one; the title
    // and the column are left for the person to fill in.
    if on == COMPLETED
        && let Some(link) = def
            .get_mut("links")
            .and_then(Value::as_array_mut)
            .and_then(|links| links.last_mut())
    {
        link["action"] = json!({ "kind": "create_card", "title": "", "column_id": 0 });
    }
    true
}

/// Drops the failed-item link of a node when it was one of the `removed` links.
fn forget_failed(def: &mut Value, removed: &[Value]) {
    let left = items(def, "links").to_vec();
    let Some(nodes) = def.get_mut("nodes").and_then(Value::as_array_mut) else {
        return;
    };
    for node in nodes {
        let own = text(node, "key").to_string();
        let Some(batch) = node.get_mut("batch").and_then(Value::as_object_mut) else {
            continue;
        };
        let gone = batch
            .get("failed_link")
            .and_then(Value::as_str)
            .is_some_and(|failed| {
                let it = |l: &Value| text(l, "key") == failed && text(l, "from") == own;
                removed.iter().any(it) && !left.iter().any(it)
            });
        if gone {
            batch.remove("failed_link");
        }
    }
}

/// Deletes a node and the links from and to it.
fn delete_node(def: &mut Value, at: usize) -> bool {
    let Some(nodes) = def.get_mut("nodes").and_then(Value::as_array_mut) else {
        return false;
    };
    if at >= nodes.len() {
        return false;
    }
    let node = nodes.remove(at);
    let key = text(&node, "key");
    // Links naming a key another node has too still lead somewhere.
    if key.is_empty() || count(nodes, key) > 0 {
        return true;
    }
    let mut removed = Vec::new();
    if let Some(links) = def.get_mut("links").and_then(Value::as_array_mut) {
        links.retain(|link| {
            let touches = text(link, "from") == key || text(link, "to") == key;
            if touches {
                removed.push(link.clone());
            }
            !touches
        });
    }
    forget_failed(def, &removed);
    true
}

fn delete_link(def: &mut Value, at: usize) -> bool {
    let Some(links) = def.get_mut("links").and_then(Value::as_array_mut) else {
        return false;
    };
    if at >= links.len() {
        return false;
    }
    let removed = links.remove(at);
    // A block that followed the deleted one takes its place in the chain.
    let gone = text(&removed, "key");
    // Not the blocks of a test's branches: without the test they would act
    // whatever it said, so they are left for the person to place.
    let tested = removed["action"]["kind"] == "run_test";
    if is_block(&removed) && !tested && count(links, gone) == 0 {
        for link in links.iter_mut().filter(|l| text(l, "after") == gone) {
            let Some(link) = link.as_object_mut() else {
                continue;
            };
            link.remove("after");
            link.remove("branch");
            for key in ["after", "branch", "on", "condition"] {
                if let Some(value) = removed.get(key) {
                    link.insert(key.into(), value.clone());
                }
            }
        }
    }
    forget_failed(def, &[removed]);
    true
}

/// A definition stores no positions: the picture follows the order of the nodes.
fn swap_nodes(def: &mut Value, a: usize, b: usize) -> bool {
    match def.get_mut("nodes").and_then(Value::as_array_mut) {
        Some(nodes) if a < nodes.len() && b < nodes.len() => {
            nodes.swap(a, b);
            true
        }
        _ => false,
    }
}

/// Does what the button `op` asks; `false` when that changes nothing.
pub fn run(def: &mut Value, op: &str, sent: &HashMap<String, String>, choices: &Choices) -> bool {
    let agents = &choices.agents;
    if let Some(on) = op.strip_prefix("add-trigger:") {
        return add_trigger(def, on, sent);
    }
    if let Some(kind) = op.strip_prefix("add-block:") {
        return add_block(def, kind, choices);
    }
    let (name, at) = op.split_once(':').unwrap_or((op, ""));
    match (name, at.parse::<usize>().ok()) {
        ("add-node", _) => add_node(def, sent, agents),
        ("add-link", _) => add_link(def, sent),
        ("delete-node", Some(i)) => delete_node(def, i),
        ("delete-link", Some(i)) => delete_link(def, i),
        ("node-earlier", Some(i)) => i.checked_sub(1).is_some_and(|j| swap_nodes(def, i, j)),
        ("node-later", Some(i)) => i.checked_add(1).is_some_and(|j| swap_nodes(def, i, j)),
        _ => false,
    }
}

/// The keys renamed between two lists of the same items, old to new. A key that
/// was or becomes shared names nothing for certain, so it is left alone.
fn renamed(before: &[Value], after: &[Value]) -> BTreeMap<String, String> {
    before
        .iter()
        .zip(after)
        .filter_map(|(a, b)| {
            let (old, new) = (text(a, "key"), text(b, "key"));
            let certain = old != new
                && !old.is_empty()
                && !new.is_empty()
                && count(before, old) == 1
                && count(after, new) == 1;
            certain.then(|| (old.to_string(), new.to_string()))
        })
        .collect()
}

/// Makes the ends of links and the failed-item links of nodes follow the keys
/// that differ between `before` and `after`.
pub fn carry_renames(before: &Value, after: &mut Value) {
    let nodes = renamed(items(before, "nodes"), items(after, "nodes"));
    let links = renamed(items(before, "links"), items(after, "links"));
    if let Some(list) = after.get_mut("nodes").and_then(Value::as_array_mut) {
        for (node, old) in list.iter_mut().zip(items(before, "nodes")) {
            let Some(failed) = node.pointer_mut("/batch/failed_link") else {
                continue;
            };
            let from_here = items(before, "links").iter().any(|l| {
                Some(text(l, "key")) == failed.as_str() && text(l, "from") == text(old, "key")
            });
            if let Some(new) = failed.as_str().and_then(|key| links.get(key))
                && from_here
            {
                *failed = Value::from(new.as_str());
            }
        }
    }
    if let Some(list) = after.get_mut("links").and_then(Value::as_array_mut) {
        for link in list {
            for (side, names) in [("from", &nodes), ("to", &nodes), ("after", &links)] {
                if let Some(end) = link.get_mut(side)
                    && let Some(new) = end.as_str().and_then(|key| names.get(key))
                {
                    *end = Value::from(new.as_str());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({
            "nodes": [
                { "key": "a", "batch": { "mode": "count", "failed_link": "back" } },
                { "key": "b" }
            ],
            "links": [
                { "key": "start", "to": "a" },
                { "key": "on", "from": "a", "to": "b" },
                { "key": "back", "from": "a", "to": "b" }
            ]
        })
    }

    fn op(def: &mut Value, op: &str, pairs: &[(&str, &str)]) -> bool {
        let sent = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let choices = Choices {
            agents: vec!["bot".to_string()],
            columns: vec![(4, "Done".to_string())],
            labels: vec![(7, "bug".to_string())],
            ..Choices::default()
        };
        run(def, op, &sent, &choices)
    }

    fn keys(def: &Value, list: &str) -> Vec<String> {
        items(def, list)
            .iter()
            .map(|item| text(item, "key").to_string())
            .collect()
    }

    #[test]
    fn nodes_and_links_are_added_with_unused_keys() {
        let mut def = json!({ "name": "w" });
        assert!(op(&mut def, "add-node", &[]));
        assert!(op(&mut def, "add-node", &[]));
        assert!(op(&mut def, "add-node", &[("new.node", " node ")]));
        assert_eq!(keys(&def, "nodes"), ["node", "node-2", "node-3"]);
        assert_eq!(def["nodes"][0]["agent"], "bot");
        assert!(!op(&mut def, "add-link", &[]));
        assert!(op(&mut def, "add-link", &[("new.to", "node")]));
        let drawn = [("new.from", "node"), ("new.to", "node-2")];
        assert!(op(&mut def, "add-link", &drawn));
        assert_eq!(
            def["links"],
            json!([
                { "key": "link", "on": "issue.created",
                  "action": { "kind": "start_node" }, "to": "node" },
                { "key": "link-2", "on": "run.finished",
                  "action": { "kind": "start_node" }, "from": "node", "to": "node-2" }
            ])
        );
    }

    #[test]
    fn deleting_takes_what_named_the_deleted() {
        let mut def = sample();
        assert!(op(&mut def, "delete-link:2", &[]));
        assert_eq!(def["nodes"][0]["batch"], json!({ "mode": "count" }));

        let mut def = sample();
        assert!(op(&mut def, "delete-node:1", &[]));
        assert_eq!(keys(&def, "links"), ["start"]);
        assert_eq!(def["nodes"][0]["batch"], json!({ "mode": "count" }));
    }

    #[test]
    fn nodes_move_and_a_wrong_request_changes_nothing() {
        let mut def = sample();
        assert!(op(&mut def, "node-later:0", &[]));
        assert_eq!(keys(&def, "nodes"), ["b", "a"]);
        assert!(op(&mut def, "node-earlier:1", &[]));
        assert_eq!(def, sample());
        for wrong in [
            "node-earlier:0",
            "node-later:1",
            "delete-node:7",
            "delete-link:x",
            "check",
            "save",
        ] {
            assert!(!op(&mut def, wrong, &[]), "{wrong}");
        }
        assert_eq!(def, sample());
    }

    #[test]
    fn every_block_kind_is_in_exactly_one_group() {
        let grouped: Vec<&str> = BLOCK_GROUPS
            .iter()
            .flat_map(|(_, kinds)| kinds.iter().copied())
            .collect();
        for kind in BLOCK_KINDS {
            assert_eq!(grouped.iter().filter(|g| **g == kind).count(), 1, "{kind}");
        }
        assert_eq!(grouped.len(), BLOCK_KINDS.len());
    }

    #[test]
    fn blocks_are_added_chained_and_deleted() {
        let mut def = json!({ "name": "w" });
        for kind in BLOCK_KINDS {
            assert!(op(&mut def, &format!("add-block:{kind}"), &[]), "{kind}");
        }
        assert!(!op(&mut def, "add-block:delegate", &[]));
        assert_eq!(def["links"][0]["action"]["column_id"], 4);
        assert_eq!(def["links"][3]["action"]["assignee_id"], Value::Null);
        assert_eq!(def["links"][4]["action"]["label_id"], 7);
        assert_eq!(def["links"][6]["action"]["agent"], "bot");

        let join = |from, to| [("new.from", from), ("new.to", to)];
        assert!(op(
            &mut def,
            "add-link",
            &join("block:move", "block:comment")
        ));
        assert!(op(
            &mut def,
            "add-link",
            &join("block:comment", "block:assign")
        ));
        assert!(!op(&mut def, "add-link", &join("a", "block:assign")));
        assert!(!op(&mut def, "add-link", &join("block:move", "block:move")));
        assert_eq!(def["links"][1]["after"], "move");
        assert_eq!(def["links"][1].get("on"), None);

        // The chain closes around a deleted block, and its head passes on its event.
        assert!(op(&mut def, "delete-link:1", &[]));
        assert_eq!(def["links"][2]["after"], "move");
        assert!(op(&mut def, "delete-link:0", &[]));
        assert_eq!(def["links"][1]["on"], "issue.moved");
        assert_eq!(def["links"][1].get("after"), None);
    }

    #[test]
    fn renamed_keys_are_followed() {
        let mut after = sample();
        after["nodes"][0]["key"] = json!("b");
        after["nodes"][1]["key"] = json!("a");
        after["links"][2]["key"] = json!("again");
        carry_renames(&sample(), &mut after);
        assert_eq!(after["links"][0]["to"], "b");
        assert_eq!(after["links"][1]["from"], "b");
        assert_eq!(after["links"][1]["to"], "a");
        assert_eq!(after["nodes"][0]["batch"]["failed_link"], "again");

        // Two nodes with one key: nothing says which one a link meant.
        let mut after = sample();
        after["nodes"][0]["key"] = json!("b");
        carry_renames(&sample(), &mut after);
        assert_eq!(after["links"], sample()["links"]);
    }
}
