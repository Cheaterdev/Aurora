//! The dependency graph of a project: its issues as nodes and its `blocks`
//! links as edges, read only.
//!
//! Each node carries the layer it sits in (0 for an issue nothing blocks, one
//! more than its deepest blocker otherwise) and whether it is *ready*: not
//! started, with no open blocker. Ready is judged against the whole project, so
//! a filter that hides a blocker never makes its issue look ready. A cycle in
//! the links (the write path refuses to make one, but data can come from an
//! import) does not break the graph: the issues in it share a layer and are
//! reported in `cycles`.

use std::collections::HashMap;

use rusqlite::Connection;
use serde::Serialize;

use crate::StoreError;
use crate::projects::{StateType, get_project};

/// The most nodes one graph holds; the rest are left out and `truncated` says so.
pub const MAX_NODES: usize = 1000;

#[derive(Debug, Clone, Default)]
pub struct GraphFilter {
    /// Only issues counting towards this initiative.
    pub initiative: Option<i64>,
    /// Leave out completed and canceled issues.
    pub open_only: bool,
    /// Keep issues whose identifier or title contains this text, ignoring case.
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphNode {
    pub number: i64,
    pub identifier: String,
    pub title: String,
    pub state_type: StateType,
    /// The name of the column the issue is in.
    pub column: String,
    pub initiative_id: Option<i64>,
    pub assignee: Option<GraphAssignee>,
    pub layer: usize,
    pub ready: bool,
    pub cyclic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphAssignee {
    pub name: String,
    pub agent: bool,
}

/// `from` blocks `to`; both are issue numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GraphEdge {
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Graph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Each group of issues that block one another in a loop, by number.
    pub cycles: Vec<Vec<i64>>,
    pub truncated: bool,
}

struct Row {
    number: i64,
    title: String,
    state: StateType,
    column: String,
    archived: bool,
    initiative: Option<i64>,
    assignee: Option<GraphAssignee>,
}

fn is_open(state: StateType) -> bool {
    !matches!(state, StateType::Completed | StateType::Canceled)
}

pub fn dependency_graph(
    conn: &Connection,
    project_key: &str,
    filter: &GraphFilter,
) -> Result<Graph, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(
        "SELECT i.id, i.number, i.title, c.state_type, i.archived, i.initiative_id,
                c.name, u.name, u.kind
         FROM issue i JOIN \"column\" c ON c.id = i.column_id
         LEFT JOIN user u ON u.id = COALESCE(
             (SELECT h.personal_of FROM human_team h WHERE h.user_id = i.assignee_id),
             i.assignee_id)
         WHERE i.project_id = ?1 ORDER BY i.number",
    )?;
    let mut by_id: HashMap<i64, Row> = HashMap::new();
    let rows = stmt.query_map([project.id], |row| {
        let assignee = row
            .get::<_, Option<String>>(7)?
            .map(|name| -> rusqlite::Result<GraphAssignee> {
                Ok(GraphAssignee {
                    name,
                    agent: row.get::<_, Option<String>>(8)?.as_deref() == Some("agent"),
                })
            })
            .transpose()?;
        Ok((
            row.get::<_, i64>(0)?,
            Row {
                number: row.get(1)?,
                title: row.get(2)?,
                state: row.get(3)?,
                column: row.get(6)?,
                archived: row.get(4)?,
                initiative: row.get(5)?,
                assignee,
            },
        ))
    })?;
    for row in rows {
        let (id, row) = row?;
        by_id.insert(id, row);
    }
    let mut stmt = conn.prepare(
        "SELECT l.from_issue_id, l.to_issue_id FROM issue_link l
         JOIN issue t ON t.id = l.to_issue_id
         WHERE l.kind = 'blocks' AND t.project_id = ?1",
    )?;
    let links = stmt
        .query_map([project.id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut has_open_blocker: HashMap<i64, bool> = HashMap::new();
    for (from, to) in &links {
        if let Some(blocker) = by_id.get(from)
            && !blocker.archived
            && is_open(blocker.state)
        {
            has_open_blocker.insert(*to, true);
        }
    }

    let wanted = filter.text.as_deref().map(str::to_lowercase);
    let mut kept: Vec<(i64, &Row)> = by_id
        .iter()
        .filter(|(_, row)| !row.archived)
        .filter(|(_, row)| !filter.open_only || is_open(row.state))
        .filter(|(_, row)| filter.initiative.is_none() || row.initiative == filter.initiative)
        .filter(|(_, row)| match &wanted {
            None => true,
            Some(text) => {
                row.title.to_lowercase().contains(text)
                    || format!("{}-{}", project.key, row.number)
                        .to_lowercase()
                        .contains(text)
            }
        })
        .map(|(id, row)| (*id, row))
        .collect();
    kept.sort_by_key(|(_, row)| row.number);
    let truncated = kept.len() > MAX_NODES;
    kept.truncate(MAX_NODES);

    let index: HashMap<i64, usize> = kept
        .iter()
        .enumerate()
        .map(|(at, (id, _))| (*id, at))
        .collect();
    let mut edges: Vec<(usize, usize)> = links
        .iter()
        .filter_map(|(from, to)| Some((*index.get(from)?, *index.get(to)?)))
        .collect();
    edges.sort_unstable();
    edges.dedup();

    let (component, count) = components(kept.len(), &edges);
    let mut size = vec![0usize; count];
    for c in &component {
        size[*c] += 1;
    }
    let layers = layers_of(&component, count, &edges);

    let nodes = kept
        .iter()
        .enumerate()
        .map(|(at, (id, row))| GraphNode {
            number: row.number,
            identifier: format!("{}-{}", project.key, row.number),
            title: row.title.clone(),
            state_type: row.state,
            column: row.column.clone(),
            initiative_id: row.initiative,
            assignee: row.assignee.clone(),
            layer: layers[component[at]],
            ready: matches!(row.state, StateType::Backlog | StateType::Unstarted)
                && !has_open_blocker.contains_key(id),
            cyclic: size[component[at]] > 1,
        })
        .collect::<Vec<_>>();
    let mut cycles: Vec<Vec<i64>> = Vec::new();
    for (c, members) in size.iter().enumerate() {
        if *members > 1 {
            cycles.push(
                nodes
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| component[*at] == c)
                    .map(|(_, node)| node.number)
                    .collect(),
            );
        }
    }
    cycles.sort();
    Ok(Graph {
        edges: edges
            .iter()
            .map(|(from, to)| GraphEdge {
                from: nodes[*from].number,
                to: nodes[*to].number,
            })
            .collect(),
        nodes,
        cycles,
        truncated,
    })
}

/// Strongly connected components (Tarjan, without recursion so a long chain
/// cannot overflow the stack). Returns each node's component and the count.
/// Components are numbered in the order they complete, so a component comes
/// after every component reachable from it.
fn components(n: usize, edges: &[(usize, usize)]) -> (Vec<usize>, usize) {
    let mut next: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (from, to) in edges {
        next[*from].push(*to);
    }
    const NONE: usize = usize::MAX;
    let mut order = vec![NONE; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut component = vec![NONE; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut counter = 0usize;
    let mut count = 0usize;
    for root in 0..n {
        if order[root] != NONE {
            continue;
        }
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        order[root] = counter;
        low[root] = counter;
        counter += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(&(node, at)) = work.last() {
            if let Some(&target) = next[node].get(at) {
                if let Some(top) = work.last_mut() {
                    top.1 += 1;
                }
                if order[target] == NONE {
                    order[target] = counter;
                    low[target] = counter;
                    counter += 1;
                    stack.push(target);
                    on_stack[target] = true;
                    work.push((target, 0));
                } else if on_stack[target] {
                    low[node] = low[node].min(order[target]);
                }
            } else {
                work.pop();
                if let Some(&(parent, _)) = work.last() {
                    low[parent] = low[parent].min(low[node]);
                }
                if low[node] == order[node] {
                    while let Some(member) = stack.pop() {
                        on_stack[member] = false;
                        component[member] = count;
                        if member == node {
                            break;
                        }
                    }
                    count += 1;
                }
            }
        }
    }
    (component, count)
}

/// The longest distance from a source to each component, over the edges
/// between different components.
fn layers_of(component: &[usize], count: usize, edges: &[(usize, usize)]) -> Vec<usize> {
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (from, to) in edges {
        if component[*from] != component[*to] {
            out[component[*from]].push(component[*to]);
        }
    }
    let mut layer = vec![0usize; count];
    for c in (0..count).rev() {
        for &to in &out[c] {
            layer[to] = layer[to].max(layer[c] + 1);
        }
    }
    layer
}
