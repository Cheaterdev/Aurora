//! The dependency graph page of a project (`/p/{key}/graph`): its issues as
//! boxes joined by arrows for `blocks` links, blockers to the left of what they
//! block. The data comes from `aurora_store::graph`; this module places the
//! boxes and draws them as inline SVG, and `assets/app.js` only zooms.
//!
//! Titles are untrusted text and only ever reach the page through maud, which
//! escapes them. The drawing carries no inline style or script, so it passes
//! the page's content security policy.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::graph::{self, Graph, GraphFilter, GraphNode};
use aurora_store::initiatives::{self, InitiativeView};
use aurora_store::projects::{self, Project, StateType};
use aurora_store::{Store, StoreError, now_millis};
use axum::Extension;
use axum::extract::{Path, Query, State};
use maud::{Markup, html};
use serde::Deserialize;

use super::forms::flash;
use super::view::{Frame, layout};
use super::{PageResult, no_store, ok};

pub(super) const NODE_W: i64 = 216;
pub(super) const NODE_H: i64 = 52;
const GAP_X: i64 = 88;
const GAP_Y: i64 = 14;
const PAD: i64 = 16;
/// How far an arrow that does not go left to right swings out to the right.
const LOOP: i64 = 56;
/// Longest title drawn in a box, in characters; the whole title is the tooltip.
const TITLE_CHARS: usize = 26;
const MAX_TEXT_CHARS: usize = 200;

#[derive(Deserialize)]
pub(super) struct GraphQuery {
    initiative: Option<String>,
    open: Option<String>,
    q: Option<String>,
}

pub struct GraphPage {
    pub user: User,
    pub project: Project,
    pub initiatives: Vec<InitiativeView>,
    pub graph: Graph,
    pub initiative: Option<i64>,
    pub open_only: bool,
    pub text: String,
}

impl GraphQuery {
    fn initiative(&self) -> Option<i64> {
        self.initiative
            .as_deref()
            .and_then(|text| text.trim().parse().ok())
    }

    fn open_only(&self) -> bool {
        matches!(self.open.as_deref(), Some("1" | "true" | "on" | "yes"))
    }

    fn text(&self) -> String {
        self.q
            .as_deref()
            .unwrap_or("")
            .trim()
            .chars()
            .take(MAX_TEXT_CHARS)
            .collect()
    }
}

fn load(
    conn: &aurora_store::rusqlite::Connection,
    principal: &Principal,
    key: &str,
    query: &GraphQuery,
) -> Result<GraphPage, StoreError> {
    let project = projects::get_project(conn, key)?;
    let text = query.text();
    let filter = GraphFilter {
        initiative: query.initiative(),
        open_only: query.open_only(),
        text: (!text.is_empty()).then(|| text.clone()),
    };
    Ok(GraphPage {
        user: store_auth::get_user(conn, principal.user_id)?,
        initiatives: initiatives::list_initiatives(conn, now_millis(), key, None)?,
        graph: graph::dependency_graph(conn, key, &filter)?,
        project,
        initiative: filter.initiative,
        open_only: filter.open_only,
        text,
    })
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<GraphQuery>,
) -> PageResult {
    let data = store
        .read(move |c| load(c, &principal, &key, &query))
        .await?;
    Ok(no_store(ok(view(&data))))
}

// ---- layout ----

/// Where one node sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Placed {
    pub x: i64,
    pub y: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Layout {
    /// By index into `graph.nodes`.
    pub places: Vec<Placed>,
    pub width: i64,
    pub height: i64,
}

/// One column per layer, left to right. Inside a layer the boxes are ordered by
/// the average row of the boxes that block them, which keeps arrows short, and
/// by issue number where that ties.
pub(super) fn place(graph: &Graph) -> Layout {
    let count = graph.nodes.len();
    let index_of = |number: i64| graph.nodes.iter().position(|n| n.number == number);
    let mut blockers: Vec<Vec<usize>> = vec![Vec::new(); count];
    for edge in &graph.edges {
        if let (Some(from), Some(to)) = (index_of(edge.from), index_of(edge.to)) {
            blockers[to].push(from);
        }
    }
    let depth = graph
        .nodes
        .iter()
        .map(|n| n.layer)
        .max()
        .map_or(0, |d| d + 1);
    let mut rows: Vec<Vec<usize>> = vec![Vec::new(); depth];
    for (at, node) in graph.nodes.iter().enumerate() {
        rows[node.layer].push(at);
    }
    let mut row_of = vec![usize::MAX; count];
    for layer in &mut rows {
        let score = |at: usize, row_of: &[usize]| -> Option<f64> {
            let placed: Vec<usize> = blockers[at]
                .iter()
                .map(|b| row_of[*b])
                .filter(|r| *r != usize::MAX)
                .collect();
            (!placed.is_empty()).then(|| placed.iter().sum::<usize>() as f64 / placed.len() as f64)
        };
        layer.sort_by(|a, b| {
            let (sa, sb) = (score(*a, &row_of), score(*b, &row_of));
            match (sa, sb) {
                (Some(x), Some(y)) => x.total_cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then(graph.nodes[*a].number.cmp(&graph.nodes[*b].number))
        });
        for (row, at) in layer.iter().enumerate() {
            row_of[*at] = row;
        }
    }
    let mut places = vec![Placed { x: 0, y: 0 }; count];
    let mut tallest = 0usize;
    for (layer, members) in rows.iter().enumerate() {
        tallest = tallest.max(members.len());
        for (row, at) in members.iter().enumerate() {
            places[*at] = Placed {
                x: PAD + layer as i64 * (NODE_W + GAP_X),
                y: PAD + row as i64 * (NODE_H + GAP_Y),
            };
        }
    }
    let columns = depth as i64;
    Layout {
        width: PAD * 2 + (columns * (NODE_W + GAP_X) - GAP_X).max(NODE_W) + LOOP,
        height: PAD * 2 + (tallest as i64 * (NODE_H + GAP_Y) - GAP_Y).max(NODE_H),
        places,
    }
}

/// The path of an arrow from the right side of `from` to `to`.
fn edge_path(from: Placed, from_layer: usize, to: Placed, to_layer: usize) -> String {
    let (x1, y1) = (from.x + NODE_W, from.y + NODE_H / 2);
    let y2 = to.y + NODE_H / 2;
    if to_layer > from_layer {
        let x2 = to.x;
        let swing = ((x2 - x1) / 2).max(GAP_X / 2);
        format!(
            "M{x1} {y1} C{} {y1} {} {y2} {x2} {y2}",
            x1 + swing,
            x2 - swing
        )
    } else {
        // Same layer or backwards (only a cycle does this): leave and enter on
        // the right, so the arrow does not run through the boxes.
        let x2 = to.x + NODE_W;
        let out = x1.max(x2) + LOOP;
        format!("M{x1} {y1} C{out} {y1} {out} {y2} {x2} {y2}")
    }
}

// ---- view ----

pub(super) fn shorten(title: &str) -> String {
    if title.chars().count() <= TITLE_CHARS {
        title.to_string()
    } else {
        let mut short: String = title.chars().take(TITLE_CHARS - 1).collect();
        short.push('\u{2026}');
        short
    }
}

/// The word a box shows next to its identifier, so colour is never the only cue.
fn status_word(node: &GraphNode) -> &'static str {
    if node.cyclic {
        return "in a cycle";
    }
    match node.state_type {
        StateType::Completed => "done",
        StateType::Canceled => "canceled",
        StateType::Started => "started",
        StateType::Backlog | StateType::Unstarted if node.ready => "ready",
        StateType::Backlog | StateType::Unstarted => "blocked",
    }
}

fn node_class(node: &GraphNode) -> String {
    let state = match node.state_type {
        StateType::Backlog | StateType::Unstarted => "gs-todo",
        StateType::Started => "gs-started",
        StateType::Completed => "gs-done",
        StateType::Canceled => "gs-canceled",
    };
    let mut class = format!("gnode {state}");
    if node.ready {
        class.push_str(" is-ready");
    }
    if node.cyclic {
        class.push_str(" is-cycle");
    }
    class
}

fn drawing(data: &GraphPage) -> Markup {
    let graph = &data.graph;
    let layout = place(graph);
    let key = &data.project.key;
    let in_cycle = |from: i64, to: i64| {
        graph
            .cycles
            .iter()
            .any(|group| group.contains(&from) && group.contains(&to))
    };
    let at = |number: i64| graph.nodes.iter().position(|n| n.number == number);
    let label = format!(
        "Dependency graph of {key}: {} issues, {} blocking links",
        graph.nodes.len(),
        graph.edges.len()
    );
    html! {
        svg.depgraph xmlns="http://www.w3.org/2000/svg"
            viewBox={ "0 0 " (layout.width) " " (layout.height) }
            width=(layout.width) height=(layout.height)
            data-width=(layout.width) data-height=(layout.height)
            role="group" aria-label=(label) {
            defs {
                marker #dg-arrow viewBox="0 0 10 10" refX="9" refY="5"
                    markerWidth="8" markerHeight="8" orient="auto" {
                    path.garrow d="M0 0L10 5L0 10z" {}
                }
                marker #dg-arrow-cycle viewBox="0 0 10 10" refX="9" refY="5"
                    markerWidth="8" markerHeight="8" orient="auto" {
                    path.garrow-cycle d="M0 0L10 5L0 10z" {}
                }
            }
            g.gedges {
                @for edge in &graph.edges {
                    @if let (Some(from), Some(to)) = (at(edge.from), at(edge.to)) {
                        @let cycle = in_cycle(edge.from, edge.to);
                        path class=(if cycle { "gedge gedge-cycle" } else { "gedge" })
                            d=(edge_path(
                                layout.places[from], graph.nodes[from].layer,
                                layout.places[to], graph.nodes[to].layer,
                            ))
                            marker-end=(if cycle { "url(#dg-arrow-cycle)" } else { "url(#dg-arrow)" }) {
                            title {
                                (graph.nodes[from].identifier) " blocks " (graph.nodes[to].identifier)
                            }
                        }
                    }
                }
            }
            g.gnodes {
                @for (n, node) in graph.nodes.iter().enumerate() {
                    @let place = layout.places[n];
                    @let word = status_word(node);
                    a class=(node_class(node)) href={ "/p/" (key) "/" (node.number) }
                        aria-label={ (node.identifier) " " (node.title) ", " (word) } {
                        title { (node.identifier) " " (node.title) " (" (word) ")" }
                        rect x=(place.x) y=(place.y) width=(NODE_W) height=(NODE_H) rx="8" {}
                        text.gid x=(place.x + 10) y=(place.y + 20) { (node.identifier) }
                        text.gword x=(place.x + NODE_W - 10) y=(place.y + 20) text-anchor="end" { (word) }
                        text.gtitle x=(place.x + 10) y=(place.y + 40) { (shorten(&node.title)) }
                    }
                }
            }
        }
    }
}

fn filters(data: &GraphPage) -> Markup {
    let key = &data.project.key;
    html! {
        form.search-filters.graph-filters method="get" action={ "/p/" (key) "/graph" } role="search" aria-label="Filter the graph" {
            div.field {
                label for="graph-q" { "Text" }
                input #graph-q type="search" name="q" value=(data.text) maxlength="200"
                    placeholder="Title or KEY-n" autocomplete="off";
            }
            div.field {
                label for="graph-initiative" { "Initiative" }
                select #graph-initiative name="initiative" {
                    option value="" selected[data.initiative.is_none()] { "All issues" }
                    @for view in &data.initiatives {
                        option value=(view.initiative.id) selected[data.initiative == Some(view.initiative.id)] {
                            (view.initiative.name)
                        }
                    }
                }
            }
            div.field.check {
                input #graph-open type="checkbox" name="open" value="1" checked[data.open_only];
                label for="graph-open" { "Open tasks only" }
            }
            button type="submit" { "Apply" }
            @if data.initiative.is_some() || data.open_only || !data.text.is_empty() {
                a.button href={ "/p/" (key) "/graph" } { "Clear" }
            }
        }
    }
}

pub(super) fn view(data: &GraphPage) -> Markup {
    let key = &data.project.key;
    let title = format!("Dependency graph of {key}");
    let mut frame = Frame::new(&title, "graph");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let graph = &data.graph;
    let ready = graph.nodes.iter().filter(|n| n.ready).count();
    layout(
        &frame,
        html! {
            article.page.graph-page {
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/p/" (key) } { (data.project.name) }
                    " / "
                    span { "Dependency graph" }
                }
                div.issue-head { h1 { "Dependency graph" } }
                p.hint {
                    "Each box is an issue and each arrow says the issue at its tail blocks the one at its head, "
                    "so blockers come first from left to right. A box marked ready is not started and has no open blocker."
                }
                (filters(data))
                @if graph.truncated {
                    (flash(Some("The graph is too big to draw in full: only the first issues by number are shown. Narrow it with a filter."), None))
                }
                @if !graph.cycles.is_empty() {
                    div.notice.cycle-warning role="alert" {
                        p {
                            strong { "These issues block one another in a loop, so none of them can start:" }
                        }
                        ul {
                            @for group in &graph.cycles {
                                li {
                                    @for (n, number) in group.iter().enumerate() {
                                        @if n > 0 { ", " }
                                        a href={ "/p/" (key) "/" (number) } { (key) "-" (number) }
                                    }
                                }
                            }
                        }
                        p { "Remove one of the links on an issue page to break the loop." }
                    }
                }
                @if graph.nodes.is_empty() {
                    p.empty {
                        @if data.initiative.is_some() || data.open_only || !data.text.is_empty() {
                            "No issues match this filter."
                        } @else {
                            "This project has no issues yet."
                        }
                    }
                } @else {
                    p.graph-summary {
                        (graph.nodes.len()) " issues, " (graph.edges.len()) " links, "
                        (ready) " ready to start."
                    }
                    ul.graph-legend aria-label="Legend" {
                        li { span.swatch.gs-todo {} " not started" }
                        li { span.swatch.gs-todo.is-ready {} " ready to start" }
                        li { span.swatch.gs-started {} " started" }
                        li { span.swatch.gs-done {} " done" }
                        li { span.swatch.gs-canceled {} " canceled" }
                    }
                    div.graph-view data-graph-view {
                        div.graph-tools role="group" aria-label="Zoom" {
                            button type="button" data-graph-zoom="out" aria-label="Zoom out" { "\u{2212}" }
                            button type="button" data-graph-zoom="in" aria-label="Zoom in" { "+" }
                            button type="button" data-graph-zoom="fit" { "Fit width" }
                            button type="button" data-graph-zoom="reset" { "100%" }
                        }
                        div.graph-scroll tabindex="0" role="region" aria-label="Dependency graph, scrollable" {
                            (drawing(data))
                        }
                    }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use aurora_store::graph::GraphEdge;

    use super::*;

    fn node(number: i64, layer: usize) -> GraphNode {
        GraphNode {
            number,
            identifier: format!("TRK-{number}"),
            title: format!("Issue {number}"),
            state_type: StateType::Unstarted,
            initiative_id: None,
            layer,
            ready: layer == 0,
            cyclic: false,
        }
    }

    fn graph(nodes: Vec<GraphNode>, edges: &[(i64, i64)]) -> Graph {
        Graph {
            nodes,
            edges: edges
                .iter()
                .map(|(from, to)| GraphEdge {
                    from: *from,
                    to: *to,
                })
                .collect(),
            cycles: Vec::new(),
            truncated: false,
        }
    }

    #[test]
    fn blockers_are_placed_to_the_left_of_what_they_block() {
        let g = graph(vec![node(1, 0), node(2, 1), node(3, 2)], &[(1, 2), (2, 3)]);
        let layout = place(&g);
        assert!(layout.places[0].x < layout.places[1].x);
        assert!(layout.places[1].x < layout.places[2].x);
        assert!(layout.width > layout.places[2].x + NODE_W);
    }

    #[test]
    fn rows_follow_the_blockers_and_then_the_number() {
        // 3 and 4 are both in layer 1; 4 is blocked by the upper box (1), 3 by the lower (2).
        let g = graph(
            vec![node(1, 0), node(2, 0), node(3, 1), node(4, 1)],
            &[(2, 3), (1, 4)],
        );
        let layout = place(&g);
        assert!(layout.places[3].y < layout.places[2].y, "{layout:?}");
        assert_eq!(
            layout.places[0].y,
            layout.places[0].y.min(layout.places[1].y)
        );
    }

    #[test]
    fn an_empty_graph_has_a_small_canvas() {
        let layout = place(&graph(Vec::new(), &[]));
        assert!(layout.places.is_empty());
        assert!(layout.width > 0 && layout.height > 0);
    }

    #[test]
    fn long_titles_are_cut_with_an_ellipsis() {
        assert_eq!(shorten("short"), "short");
        let cut = shorten(&"x".repeat(60));
        assert_eq!(cut.chars().count(), TITLE_CHARS);
        assert!(cut.ends_with('\u{2026}'));
    }
}
