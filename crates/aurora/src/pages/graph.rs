//! The dependency graph page of a project (`/p/{key}/graph`): its issues as
//! boxes joined by arrows for `blocks` links, blockers to the left of what they
//! block. The data comes from `aurora_store::graph`; this module places the
//! boxes and draws them as inline SVG, and `assets/app.js` zooms, pans, lights
//! up a box's chain and opens the sheet with its links.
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

use super::runs_view::filter_picker;
use super::view::{Frame, layout};
use super::{PageResult, listing, no_store, ok, shell};

/// The box size of the idea graph, which keeps the older, smaller boxes.
pub(super) const NODE_W: i64 = 216;
pub(super) const NODE_H: i64 = 52;
const BOX_W: i64 = 232;
const BOX_H: i64 = 76;
const GAP_X: i64 = 88;
const GAP_Y: i64 = 20;
const PAD: i64 = 24;
/// Room above the boxes for the column heads.
const HEAD: i64 = 44;
/// How far an arrow that does not go left to right swings out to the right.
const LOOP: i64 = 56;
/// Longest title the idea graph draws in a box; the whole title is the tooltip.
const TITLE_CHARS: usize = 26;
/// Longest line of a title in a dependency graph box, two lines at most.
const LINE_CHARS: usize = 28;
const MAX_TEXT_CHARS: usize = 200;
const ICON_TARGET: &str = "M12 4a8 8 0 1 0 0 16 8 8 0 1 0 0-16z M12 9a3 3 0 1 0 0 6 3 3 0 1 0 0-6z";
const ICON_ZOOM_IN: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5 M8 11h6 M11 8v6";
const ICON_ZOOM_OUT: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5 M8 11h6";
const ICON_FIT: &str = "M4 9V4h5 M20 9V4h-5 M4 15v5h5 M20 15v5h-5";
/// The agent mark inside an avatar circle, on a 16-unit box.
const AGENT_MARK: &str = "M8 2v3M3 5h10v8H3zM6 8v2M10 8v2";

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

impl GraphPage {
    fn filtered(&self) -> bool {
        self.initiative.is_some() || self.open_only || !self.text.is_empty()
    }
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

/// Where one box sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Placed {
    pub x: i64,
    pub y: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Layout {
    /// By index into `graph.nodes`.
    pub places: Vec<Placed>,
    pub columns: usize,
    pub width: i64,
    pub height: i64,
}

/// One column per layer, left to right. Inside a layer the boxes are ordered by
/// the average row of the boxes that block them, and each sits level with that
/// average where the box above leaves room, so most arrows run straight. Ties
/// go by issue number.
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
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); depth];
    for (at, node) in graph.nodes.iter().enumerate() {
        layers[node.layer].push(at);
    }
    let mut row_of: Vec<Option<f64>> = vec![None; count];
    let mut lowest = 0f64;
    for layer in &mut layers {
        let score = |at: usize, row_of: &[Option<f64>]| -> Option<f64> {
            let placed: Vec<f64> = blockers[at].iter().filter_map(|b| row_of[*b]).collect();
            (!placed.is_empty()).then(|| placed.iter().sum::<f64>() / placed.len() as f64)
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
        let mut last: Option<f64> = None;
        for at in layer.iter() {
            let next = last.map_or(0.0, |l| l + 1.0);
            let row = score(*at, &row_of).map_or(next, |want| want.max(next));
            row_of[*at] = Some(row);
            lowest = lowest.max(row);
            last = Some(row);
        }
    }
    let mut places = vec![Placed { x: 0, y: 0 }; count];
    for (layer, members) in layers.iter().enumerate() {
        for at in members {
            let row = row_of[*at].unwrap_or(0.0);
            places[*at] = Placed {
                x: PAD + layer as i64 * (BOX_W + GAP_X),
                y: HEAD + (row * (BOX_H + GAP_Y) as f64).round() as i64,
            };
        }
    }
    let columns = depth as i64;
    Layout {
        width: PAD * 2 + (columns * (BOX_W + GAP_X) - GAP_X).max(BOX_W) + LOOP,
        height: HEAD + (lowest * (BOX_H + GAP_Y) as f64).round() as i64 + BOX_H + PAD,
        columns: depth,
        places,
    }
}

/// The path of an arrow from the right side of `from` to `to`.
fn edge_path(from: Placed, from_layer: usize, to: Placed, to_layer: usize) -> String {
    let (x1, y1) = (from.x + BOX_W, from.y + BOX_H / 2);
    let y2 = to.y + BOX_H / 2;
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
        let x2 = to.x + BOX_W;
        let out = x1.max(x2) + LOOP;
        format!("M{x1} {y1} C{out} {y1} {out} {y2} {x2} {y2}")
    }
}

// ---- view ----

/// A title cut to [`TITLE_CHARS`], for the idea graph's one-line boxes.
pub(super) fn shorten(title: &str) -> String {
    if title.chars().count() <= TITLE_CHARS {
        title.to_string()
    } else {
        let mut short: String = title.chars().take(TITLE_CHARS - 1).collect();
        short.push('\u{2026}');
        short
    }
}

/// A title on at most two lines, broken between words; what does not fit ends
/// in an ellipsis. `second` is the room on the second line, which shares the
/// box's bottom edge with the avatar.
fn title_lines(title: &str, second: usize) -> Vec<String> {
    let mut lines: Vec<String> = vec![String::new()];
    for word in title.split_whitespace() {
        let full = lines.len() == 2;
        let room = if full { second } else { LINE_CHARS };
        let Some(line) = lines.last_mut() else { break };
        let fits =
            line.chars().count() + word.chars().count() + usize::from(!line.is_empty()) <= room;
        if line.is_empty() || fits {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        } else if full {
            line.push(' ');
            line.push_str(word);
            break;
        } else {
            lines.push(word.to_string());
        }
    }
    for (n, line) in lines.iter_mut().enumerate() {
        let room = if n == 0 { LINE_CHARS } else { second };
        if line.chars().count() > room {
            let mut cut: String = line.chars().take(room - 1).collect();
            cut.push('\u{2026}');
            *line = cut;
        }
    }
    lines
}

/// "AK" for "Alex Kim", "A" for "alex".
fn initials(name: &str) -> String {
    name.split_whitespace()
        .take(2)
        .filter_map(|word| word.chars().next())
        .flat_map(char::to_uppercase)
        .collect()
}

/// The state a box shows, as a key for the styles and as a word, so colour is
/// never the only cue.
fn state_of(node: &GraphNode) -> (&'static str, &'static str) {
    if node.cyclic {
        return ("loop", "In a loop");
    }
    match node.state_type {
        StateType::Completed => ("done", "Done"),
        StateType::Canceled => ("canceled", "Canceled"),
        StateType::Started => ("started", "Started"),
        StateType::Backlog | StateType::Unstarted if node.ready => ("ready", "Ready"),
        StateType::Backlog | StateType::Unstarted => ("blocked", "Blocked"),
    }
}

fn finished(node: &GraphNode) -> bool {
    matches!(node.state_type, StateType::Completed | StateType::Canceled)
}

fn node_box(key: &str, node: &GraphNode, place: Placed) -> Markup {
    let (state, word) = state_of(node);
    let pill = 14 + 6 * word.chars().count() as i64;
    let who = node
        .assignee
        .as_ref()
        .map(|a| a.name.as_str())
        .unwrap_or("");
    html! {
        a.dg-node data-s=(state) data-id=(node.identifier) data-title=(node.title)
            data-word=(word) data-column=(node.column) data-who=(who)
            href={ "/p/" (key) "/" (node.number) }
            transform={ "translate(" (place.x) " " (place.y) ")" }
            aria-label={ (node.identifier) " " (node.title) ", " (word.to_lowercase()) } {
            title { (node.identifier) " " (node.title) " (" (word.to_lowercase()) ")" }
            rect.dg-box width=(BOX_W) height=(BOX_H) rx="10" {}
            rect.dg-stripe x="0" y="10" width="4" height=(BOX_H - 20) rx="2" {}
            text.dg-id x="12" y="23" { (node.identifier) }
            rect.dg-pill x=(BOX_W - 10 - pill) y="9" width=(pill) height="19" rx="9.5" {}
            text.dg-pill-t x=(BOX_W - 10 - pill / 2) y="22.5" text-anchor="middle" { (word) }
            @let second = if node.assignee.is_some() { LINE_CHARS - 4 } else { LINE_CHARS };
            @for (n, line) in title_lines(&node.title, second).iter().enumerate() {
                text.dg-title x="12" y=(44 + n as i64 * 17) { (line) }
            }
            @if let Some(person) = &node.assignee {
                @let (cx, cy) = (BOX_W - 20, BOX_H - 18);
                @if person.agent {
                    circle.dg-av.agent cx=(cx) cy=(cy) r="10" {}
                    path.dg-av-mark d=(AGENT_MARK)
                        transform={ "translate(" (cx - 6) " " (cy - 6) ") scale(0.75)" } {}
                } @else {
                    circle.dg-av cx=(cx) cy=(cy) r="10" {}
                    text.dg-av-t x=(cx) y=(cy + 3) text-anchor="middle" { (initials(&person.name)) }
                }
            }
        }
    }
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
    let first_has_loop = graph.nodes.iter().any(|n| n.layer == 0 && n.cyclic);
    let marker = |id: &str| {
        html! {
            marker id=(id) viewBox="0 0 10 10" refX="9" refY="5"
                markerWidth="7" markerHeight="7" orient="auto" {
                path d="M0 0L10 5L0 10z" {}
            }
        }
    };
    html! {
        svg.depgraph.dg xmlns="http://www.w3.org/2000/svg"
            viewBox={ "0 0 " (layout.width) " " (layout.height) }
            width=(layout.width) height=(layout.height)
            data-width=(layout.width) data-height=(layout.height)
            role="group" aria-label=(label) {
            defs {
                (marker("dg-ah")) (marker("dg-ah-faint")) (marker("dg-ah-loop")) (marker("dg-ah-hot"))
            }
            g.dg-cols {
                @for column in 0..layout.columns {
                    @let x = PAD + column as i64 * (BOX_W + GAP_X);
                    @let n = graph.nodes.iter().filter(|node| node.layer == column).count();
                    text.dg-col x=(x) y="22" {
                        @if column == 0 && !first_has_loop { "Can start first" } @else { "Step " (column + 1) }
                    }
                    text.dg-col-n x=(x + BOX_W) y="22" text-anchor="end" {
                        (listing::count(n, "issue", "issues"))
                    }
                }
            }
            g.dg-edges {
                @for edge in &graph.edges {
                    @if let (Some(from), Some(to)) = (at(edge.from), at(edge.to)) {
                        @let (blocker, blocked) = (&graph.nodes[from], &graph.nodes[to]);
                        @let kind = if in_cycle(edge.from, edge.to) {
                            "loop"
                        } else if finished(blocker) {
                            "faint"
                        } else {
                            "open"
                        };
                        path.dg-edge data-kind=(kind)
                            data-from=(blocker.identifier) data-to=(blocked.identifier)
                            d=(edge_path(layout.places[from], blocker.layer, layout.places[to], blocked.layer))
                            marker-end={ "url(#dg-ah" (match kind { "loop" => "-loop", "faint" => "-faint", _ => "" }) ")" } {
                            title {
                                (blocker.identifier)
                                (if kind == "faint" { " blocked " } else { " blocks " })
                                (blocked.identifier)
                            }
                        }
                    }
                }
            }
            g.dg-nodes {
                @for (n, node) in graph.nodes.iter().enumerate() {
                    (node_box(key, node, layout.places[n]))
                }
            }
        }
    }
}

fn filters(data: &GraphPage) -> Markup {
    let key = &data.project.key;
    let mut initiatives = vec![(String::new(), html! { "All" })];
    initiatives.extend(data.initiatives.iter().map(|view| {
        (
            view.initiative.id.to_string(),
            html! { (view.initiative.name) },
        )
    }));
    let shown = [
        (String::new(), html! { "All issues" }),
        ("1".to_string(), html! { "Open issues only" }),
    ];
    html! {
        // A choice redraws the graph at once (the script sends the form); the
        // text applies on Enter.
        form.graph-filters method="get" action={ "/p/" (key) "/graph" } data-autosubmit
            role="search" aria-label="Filter the graph" {
            div.input-group {
                span data-align="inline-start" { (shell::icon(listing::ICON_SEARCH)) }
                input type="search" name="q" value=(data.text) maxlength="200"
                    placeholder="Filter by title or key" aria-label="Filter the graph by title or key"
                    autocomplete="off";
            }
            (filter_picker("graph-initiative", "initiative", "Initiative", &initiatives,
                &data.initiative.map(|i| i.to_string()).unwrap_or_default()))
            (filter_picker("graph-open", "open", "Show", &shown,
                if data.open_only { "1" } else { "" }))
            button.sr-only type="submit" { "Apply the filters" }
            @if data.filtered() {
                a.btn data-variant="ghost" href={ "/p/" (key) "/graph" } { "Clear filters" }
            }
        }
    }
}

fn summary(graph: &Graph) -> Markup {
    let ready = graph.nodes.iter().filter(|n| n.ready && !n.cyclic).count();
    html! {
        (listing::count(graph.nodes.len(), "issue", "issues")) " · "
        (listing::count(graph.edges.len(), "link", "links"))
        @if !graph.cycles.is_empty() {
            " · " b.dg-loop-count { (listing::count(graph.cycles.len(), "loop", "loops")) }
        }
        @if ready > 0 {
            " · " b.dg-ready-count { (ready) " ready to start" }
        }
    }
}

fn loop_alert(data: &GraphPage) -> Markup {
    let key = &data.project.key;
    let cycles = &data.graph.cycles;
    let issues: usize = cycles.iter().map(Vec::len).sum();
    html! {
        div.alert data-variant="destructive" role="alert" {
            (shell::icon(listing::ICON_WARN))
            h2 { (issues) " issues block one another in a loop, so none of them can start" }
            section {
                @for group in cycles {
                    p {
                        @for (n, number) in group.iter().enumerate() {
                            @if n > 0 { @if n + 1 == group.len() { " and " } @else { ", " } }
                            a href={ "/p/" (key) "/" (number) } { (key) "-" (number) }
                        }
                        " wait for one another."
                    }
                }
                p { "Remove one of these links on an issue page to break the loop. Its arrows are red and dashed." }
            }
        }
    }
}

fn legend(graph: &Graph) -> Markup {
    let items = [
        ("ready", "Ready to start"),
        ("blocked", "Blocked"),
        ("started", "Started"),
        ("done", "Done"),
    ];
    html! {
        ul.dg-legend aria-label="Legend" {
            @for (state, word) in items {
                li { span.dg-lg data-s=(state) {} (word) }
            }
            @if !graph.cycles.is_empty() {
                li { span.dg-lg data-s="loop" {} "In a loop" }
            }
        }
    }
}

/// The sheet a box opens: the script fills it from the drawing.
fn issue_sheet() -> Markup {
    listing::sheet(
        "graph-issue",
        "Issue",
        "",
        false,
        html! {
            section.dg-sheet {
                p { span.badge data-variant="outline" #graph-issue-state {} }
                h3.dg-sub { "Waits for " span.badge data-variant="secondary" #graph-wait-n {} }
                ul.dg-links #graph-wait {}
                h3.dg-sub { "Blocks " span.badge data-variant="secondary" #graph-block-n {} }
                ul.dg-links #graph-block {}
            }
            footer {
                a.btn #graph-issue-open href="#" { "Open issue" }
                button.btn data-variant="outline" type="button" #graph-issue-focus {
                    (shell::icon(ICON_TARGET)) "Show only this chain"
                }
            }
        },
    )
}

fn graph_card(data: &GraphPage) -> Markup {
    let graph = &data.graph;
    html! {
        section.card.dg-card data-graph-view {
            header.dg-bar {
                (legend(graph))
                span.spacer {}
                div.button-group role="group" aria-label="Zoom" {
                    button.btn data-variant="outline" data-size="icon-sm" type="button"
                        data-graph-zoom="out" aria-label="Zoom out" { (shell::icon(ICON_ZOOM_OUT)) }
                    button.btn.dg-level data-variant="outline" data-size="sm" type="button"
                        data-graph-zoom="reset" aria-label="Back to 100%" { "100%" }
                    button.btn data-variant="outline" data-size="icon-sm" type="button"
                        data-graph-zoom="in" aria-label="Zoom in" { (shell::icon(ICON_ZOOM_IN)) }
                }
                button.btn data-variant="outline" data-size="sm" type="button" data-graph-zoom="fit" {
                    (shell::icon(ICON_FIT)) "Fit"
                }
            }
            div.graph-scroll.surface-canvas tabindex="0" role="region"
                aria-label="Dependency graph, drag or scroll to move" {
                (drawing(data))
            }
            footer.dg-hint {
                span #graph-focus hidden {
                    (shell::icon(ICON_TARGET)) "Showing the chain of " b #graph-focus-id {}
                    button.btn data-variant="link" data-size="sm" type="button" #graph-focus-clear {
                        "Show everything"
                    }
                }
                span #graph-plain {
                    "Point at an issue to light up what it waits for and what waits for it · "
                    "click it for its links · drag to move · Ctrl + wheel to zoom"
                }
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
    let summary = if graph.nodes.is_empty() {
        None
    } else {
        Some(summary(graph))
    };
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.dg-page {
                (listing::head("Dependency graph", summary, filters(data)))
                @if graph.truncated {
                    div.alert role="status" {
                        (shell::icon(listing::ICON_INFO))
                        h2 { "Only part of the graph is drawn" }
                        section { p { "The project has too many issues to draw at once, so only the first ones by number are shown. Narrow it with a filter." } }
                    }
                }
                @if !graph.cycles.is_empty() { (loop_alert(data)) }
                @if graph.nodes.is_empty() {
                    div.empty {
                        header {
                            figure { (shell::icon(listing::ICON_GRAPH)) }
                            @if data.filtered() {
                                h2 { "No issues match these filters" }
                                p { "Try another initiative, or show closed issues too." }
                            } @else {
                                h2 { "This project has no issues yet" }
                                p { "Issues and the links between them show up here as boxes and arrows." }
                            }
                        }
                        @if data.filtered() {
                            section {
                                a.btn data-variant="outline" href={ "/p/" (key) "/graph" } { "Clear filters" }
                            }
                        }
                    }
                } @else {
                    (graph_card(data))
                    (issue_sheet())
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
            column: "To do".to_string(),
            initiative_id: None,
            assignee: None,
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
        assert!(layout.width > layout.places[2].x + BOX_W);
        assert_eq!(layout.columns, 3);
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
    fn a_box_sits_level_with_its_blockers() {
        // 3 is blocked by 1 and 2, so it sits halfway between them; 4 by 2 only.
        let g = graph(
            vec![node(1, 0), node(2, 0), node(3, 1), node(4, 1)],
            &[(1, 3), (2, 3), (2, 4)],
        );
        let layout = place(&g);
        let (one, two) = (layout.places[0].y, layout.places[1].y);
        assert_eq!(layout.places[2].y, (one + two) / 2, "{layout:?}");
        // The box below keeps a whole row's distance from the one above.
        assert!(layout.places[3].y >= layout.places[2].y + BOX_H + GAP_Y);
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

    #[test]
    fn titles_wrap_on_two_lines_between_words() {
        assert_eq!(
            title_lines("Ship the installer", LINE_CHARS),
            ["Ship the installer"]
        );
        assert_eq!(
            title_lines("Runner reads the plan from the stream", LINE_CHARS),
            ["Runner reads the plan from", "the stream"]
        );
        let long = title_lines(&"word ".repeat(30), LINE_CHARS);
        assert_eq!(long.len(), 2);
        assert!(long[1].ends_with('\u{2026}'), "{long:?}");
        assert!(long.iter().all(|l| l.chars().count() <= LINE_CHARS));
        // Next to an avatar the second line is shorter.
        let beside = title_lines(&"word ".repeat(30), 20);
        assert!(beside[1].chars().count() <= 20, "{beside:?}");
        let one = title_lines(&"x".repeat(40), LINE_CHARS);
        assert_eq!(one.len(), 1);
        assert!(one[0].ends_with('\u{2026}'));
    }

    #[test]
    fn initials_take_two_words() {
        assert_eq!(initials("Alex Kim"), "AK");
        assert_eq!(initials("alex"), "A");
        assert_eq!(initials("Ann Marie Lee"), "AM");
    }
}
