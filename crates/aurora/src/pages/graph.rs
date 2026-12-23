//! The dependency graph page of a project (`/p/{key}/graph`): its issues as
//! boxes joined by arrows for `blocks` links, blockers to the left of what they
//! block. The data comes from `aurora_store::graph`; this module places the
//! boxes and draws them as inline SVG on the canvas the workflow editor uses.
//! `assets/app.js` zooms and pans it, keeps the names of the steps over their
//! columns, lights up a box's chain and opens the sheet with its links.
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

use super::runs_view::{ICON_CHECK, filter_picker};
use super::settings_parts::ICON_LOCK;
use super::view::{Frame, layout};
use super::workflow_canvas::{dots, glyph};
use super::workflow_editor_view::view_tools;
use super::{PageResult, listing, no_store, ok, shell};

/// The box size of the idea graph, which keeps the older, smaller boxes.
pub(super) const NODE_W: i64 = 216;
pub(super) const NODE_H: i64 = 52;
const BOX_W: i64 = 236;
const BOX_H: i64 = 84;
const GAP_X: i64 = 62;
const GAP_Y: i64 = 24;
const PAD: i64 = 24;
/// How far an arrow that does not go left to right swings out to the right.
const LOOP: i64 = 56;
/// Longest title the idea graph draws in a box; the whole title is the tooltip.
const TITLE_CHARS: usize = 26;
/// Longest line of a title in a dependency graph box, two lines at most.
const LINE_CHARS: usize = 23;
/// Where the words of a box start, right of its icon.
const WORDS_X: i64 = 64;
const MAX_TEXT_CHARS: usize = 200;
const ICON_TARGET: &str = "M12 4a8 8 0 1 0 0 16 8 8 0 1 0 0-16z M12 9a3 3 0 1 0 0 6 3 3 0 1 0 0-6z";
/// A circle filled on one side: half done.
const ICON_HALF: &str = "M12 4a8 8 0 1 0 0 16 8 8 0 1 0 0-16z M12 4v16 M14 5v14 M16 6v12 M18 8v8";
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

/// One column per layer, left to right, each centred on the longest. Inside a
/// layer the boxes are ordered by the average row of the boxes that block them,
/// so that arrows cross little. Ties go by issue number.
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
    let most = layers.iter().map(Vec::len).max().unwrap_or(0);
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
        let first = (most - layer.len()) as f64 / 2.0;
        for (n, at) in layer.iter().enumerate() {
            row_of[*at] = Some(first + n as f64);
        }
    }
    let mut places = vec![Placed { x: 0, y: 0 }; count];
    for (layer, members) in layers.iter().enumerate() {
        for at in members {
            let row = row_of[*at].unwrap_or(0.0);
            places[*at] = Placed {
                x: PAD + layer as i64 * (BOX_W + GAP_X),
                y: PAD + (row * (BOX_H + GAP_Y) as f64).round() as i64,
            };
        }
    }
    let columns = depth as i64;
    Layout {
        width: PAD * 2 + (columns * (BOX_W + GAP_X) - GAP_X).max(BOX_W) + LOOP,
        height: PAD * 2 + (most.max(1) as i64) * (BOX_H + GAP_Y) - GAP_Y,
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
/// in an ellipsis.
fn title_lines(title: &str) -> Vec<String> {
    let mut lines: Vec<String> = vec![String::new()];
    for word in title.split_whitespace() {
        let full = lines.len() == 2;
        let Some(line) = lines.last_mut() else { break };
        let fits = line.chars().count() + word.chars().count() + usize::from(!line.is_empty())
            <= LINE_CHARS;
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
    for line in &mut lines {
        if line.chars().count() > LINE_CHARS {
            let mut cut: String = line.chars().take(LINE_CHARS - 1).collect();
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

fn state_icon(state: &str) -> &'static str {
    match state {
        "loop" => listing::ICON_ROTATE,
        "done" => ICON_CHECK,
        "canceled" => listing::ICON_BAN,
        "started" => ICON_HALF,
        "ready" => listing::ICON_PLAY,
        _ => ICON_LOCK,
    }
}

fn finished(node: &GraphNode) -> bool {
    matches!(node.state_type, StateType::Completed | StateType::Canceled)
}

fn node_box(key: &str, node: &GraphNode, place: Placed) -> Markup {
    let (state, word) = state_of(node);
    let pill = 16 + 62 * word.chars().count() as i64 / 10;
    let who = node
        .assignee
        .as_ref()
        .map(|a| a.name.as_str())
        .unwrap_or("");
    html! {
        a.dg-node data-s=(state) data-id=(node.identifier) data-title=(node.title)
            data-word=(word) data-column=(node.column) data-who=(who) data-x=(place.x)
            href={ "/p/" (key) "/" (node.number) }
            transform={ "translate(" (place.x) " " (place.y) ")" }
            aria-label={ (node.identifier) " " (node.title) ", " (word.to_lowercase()) } {
            title { (node.identifier) " " (node.title) " (" (word.to_lowercase()) ")" }
            rect.dg-box width=(BOX_W) height=(BOX_H) rx="12" {}
            rect.dg-tile x="12" y="12" width="40" height="40" rx="10" {}
            (glyph("dg-tile-i", 22, 22, 20, state_icon(state)))
            text.dg-id x=(WORDS_X) y="25" { (node.identifier) }
            rect.dg-pill x=(BOX_W - 12 - pill) y="11" width=(pill) height="20" rx="10" {}
            text.dg-pill-t x=(BOX_W - 12 - pill / 2) y="25" text-anchor="middle" { (word) }
            @for (n, line) in title_lines(&node.title).iter().enumerate() {
                text.dg-title x=(WORDS_X) y=(46 + n as i64 * 17) { (line) }
            }
            @if let Some(person) = &node.assignee {
                @let (cx, cy) = (32, 67);
                @if person.agent {
                    circle.dg-av.agent cx=(cx) cy=(cy) r="9" {}
                    path.dg-av-mark d=(AGENT_MARK)
                        transform={ "translate(" (cx - 6) " " (cy - 6) ") scale(0.75)" } {}
                } @else {
                    circle.dg-av cx=(cx) cy=(cy) r="9" {}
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
    let marker = |id: &str| {
        html! {
            marker id=(id) viewBox="0 0 10 10" refX="9" refY="5"
                markerWidth="7" markerHeight="7" orient="auto" {
                path d="M0 0L10 5L0 10z" {}
            }
        }
    };
    html! {
        svg.dg xmlns="http://www.w3.org/2000/svg"
            viewBox={ "0 0 " (layout.width) " " (layout.height) }
            width=(layout.width) height=(layout.height) tabindex="0"
            role="group" aria-label=(label) {
            defs {
                (marker("dg-ah")) (marker("dg-ah-faint")) (marker("dg-ah-loop")) (marker("dg-ah-hot"))
            }
            (dots())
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

/// The names of the steps, one over each column. A row of its own, so that it
/// stays put when the drawing moves up or down; the script places each name.
fn step_names(graph: &Graph) -> Markup {
    let columns = graph.nodes.iter().map(|n| n.layer + 1).max().unwrap_or(0);
    let first_has_loop = graph.nodes.iter().any(|n| n.layer == 0 && n.cyclic);
    html! {
        div.dg-steps {
            @for column in 0..columns {
                @let n = graph.nodes.iter().filter(|node| node.layer == column).count();
                div data-x=(PAD + column as i64 * (BOX_W + GAP_X)) data-w=(BOX_W) {
                    b { @if column == 0 && !first_has_loop { "Can start first" } @else { "Step " (column + 1) } }
                    span { (listing::count(n, "issue", "issues")) }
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
                    placeholder="Title or key" aria-label="Filter the graph by title or key"
                    autocomplete="off";
            }
            (filter_picker("graph-initiative", "initiative", "Initiative", &initiatives,
                &data.initiative.map(|i| i.to_string()).unwrap_or_default()))
            (filter_picker("graph-open", "open", "Show", &shown,
                if data.open_only { "1" } else { "" }))
            button.sr-only type="submit" { "Apply the filters" }
            @if data.filtered() {
                a.btn data-variant="ghost" data-size="sm" href={ "/p/" (key) "/graph" } { "Clear filters" }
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
            h2 {
                (issues) " issues wait for each other, so "
                (if issues == 2 { "neither" } else { "none" }) " can start"
            }
            section {
                @for group in cycles {
                    p {
                        @for (n, number) in group.iter().enumerate() {
                            @if n > 0 { @if n + 1 == group.len() { " and " } @else { ", " } }
                            a href={ "/p/" (key) "/" (number) } { (key) "-" (number) }
                        }
                    }
                }
                p { "Remove one of the red, dashed links on an issue page." }
            }
        }
    }
}

fn legend(graph: &Graph) -> Markup {
    let mut items = vec![
        ("ready", "Ready"),
        ("blocked", "Blocked"),
        ("started", "Started"),
        ("done", "Done"),
    ];
    if !graph.cycles.is_empty() {
        items.push(("loop", "In a loop"));
    }
    html! {
        ul.dg-legend aria-label="Legend" {
            @for (state, word) in items {
                li data-s=(state) { span { (shell::icon(state_icon(state))) } (word) }
            }
        }
    }
}

fn how_dialog() -> Markup {
    let steps = [
        (
            listing::ICON_GRAPH,
            "Left to right.",
            "An arrow goes from an issue to the one that waits for it. The first column can start now.",
        ),
        (
            listing::ICON_HAND,
            "Look around.",
            "Drag to move, turn the wheel to zoom, or use + \u{2212} and 0 to fit.",
        ),
        (
            listing::ICON_EYE,
            "Point at an issue",
            "to light up what it waits for and what waits for it. Click it for its links.",
        ),
    ];
    listing::dialog(
        "graph-how",
        false,
        html! {
            div {
                (listing::dialog_parts("graph-how", "How the graph works",
                    "Which issues hold up which", html! {
                    section {
                        ul.val-steps {
                            @for (icon, about, rest) in steps {
                                li {
                                    span.project-tile aria-hidden="true" { (shell::icon(icon)) }
                                    div { strong { (about) } p { (rest) } }
                                }
                            }
                        }
                    }
                    footer { button.btn type="button" data-action="close-dialog" { "Done" } }
                }))
            }
        },
    )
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
                h3.dg-sub { "Waits for " span.badge data-variant="secondary" #graph-wait-n {} }
                ul.dg-links #graph-wait {}
                h3.dg-sub { "Blocks " span.badge data-variant="secondary" #graph-block-n {} }
                ul.dg-links #graph-block {}
            }
            footer {
                button.btn data-variant="outline" type="button" #graph-issue-focus {
                    (shell::icon(ICON_TARGET)) "Show only its chain"
                }
                a.btn #graph-issue-open href="#" { "Open issue" }
            }
        },
    )
}

fn graph_card(data: &GraphPage) -> Markup {
    let graph = &data.graph;
    html! {
        section.card.wf-board.dg-card #dependency-graph aria-label="Drawing" {
            header.wf-bar {
                (filters(data))
                @if !graph.nodes.is_empty() {
                    span.dg-chain #graph-focus hidden {
                        (shell::icon(ICON_TARGET)) "Chain of " b #graph-focus-id {}
                        button.btn data-variant="ghost" data-size="icon-sm" type="button" #graph-focus-clear
                            aria-label="Show everything" title="Show everything" {
                            (shell::icon(listing::ICON_CLOSE))
                        }
                    }
                    span.wf-grow {}
                    (legend(graph))
                    (view_tools(html! {}))
                }
            }
            @if graph.nodes.is_empty() {
                div.dg-nothing {
                    (listing::tile(6, listing::ICON_SEARCH))
                    p { strong { "No issues match" } "Try other words or another initiative." }
                    a.btn data-variant="outline" data-size="sm" href={ "/p/" (data.project.key) "/graph" } {
                        "Clear filters"
                    }
                }
            } @else {
                (step_names(graph))
                div.wf-canvas.surface-canvas { (drawing(data)) }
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
    let nothing = graph.nodes.is_empty();
    let summary = if !nothing {
        summary(graph)
    } else if data.filtered() {
        html! { "0 issues match" }
    } else {
        html! { "What waits for what" }
    };
    let how = html! {
        button.btn data-variant="ghost" type="button" data-action="open-dialog" data-dialog="graph-how"
            aria-controls="graph-how" {
            (shell::icon(listing::ICON_INFO)) "How it works"
        }
    };
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.dg-page {
                (listing::head("Dependency graph", Some(summary), how))
                @if graph.truncated {
                    div.alert role="status" {
                        (shell::icon(listing::ICON_INFO))
                        h2 { "Only part of the graph is drawn" }
                        section { p { "The project has too many issues to draw at once, so only the first ones by number are shown. Narrow it with a filter." } }
                    }
                }
                @if !graph.cycles.is_empty() { (loop_alert(data)) }
                @if nothing && !data.filtered() {
                    div.empty {
                        header {
                            figure { (shell::icon(listing::ICON_GRAPH)) }
                            h2 { "No issues yet" }
                            p { "Issues show up here as boxes, with an arrow from each to what waits for it." }
                        }
                        section { a.btn href={ "/p/" (key) } { "Go to the board" } }
                    }
                } @else {
                    (graph_card(data))
                    @if !nothing { (issue_sheet()) }
                }
                (how_dialog())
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
    fn a_short_column_is_centred_on_the_longest() {
        let g = graph(vec![node(1, 0), node(2, 0), node(3, 1)], &[(1, 3), (2, 3)]);
        let layout = place(&g);
        let (one, two) = (layout.places[0].y, layout.places[1].y);
        assert_eq!(two, one + BOX_H + GAP_Y);
        assert_eq!(layout.places[2].y, (one + two) / 2, "{layout:?}");
        assert_eq!(layout.height, two + BOX_H + PAD);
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
        assert_eq!(title_lines("Ship the installer"), ["Ship the installer"]);
        assert_eq!(
            title_lines("Runner reads the plan from the stream"),
            ["Runner reads the plan", "from the stream"]
        );
        let long = title_lines(&"word ".repeat(30));
        assert_eq!(long.len(), 2);
        assert!(long[1].ends_with('\u{2026}'), "{long:?}");
        assert!(long.iter().all(|l| l.chars().count() <= LINE_CHARS));
        let one = title_lines(&"x".repeat(40));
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
