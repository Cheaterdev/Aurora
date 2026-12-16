//! The idea graph page (`/p/{key}/ideas/graph`): the ideas of a project as
//! boxes joined by arrows for their links, drawn as inline SVG and filtered by
//! stage. The boxes look and zoom like those of the dependency graph; titles
//! only reach the page through maud, which escapes them.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::ideas::{self, Idea, IdeaLink, LinkKind, Stage};
use aurora_store::projects::{self, Project};
use aurora_store::rusqlite::Connection;
use aurora_store::{Store, StoreError};
use axum::Extension;
use axum::extract::{Path, Query, State};
use maud::{Markup, html};
use serde::Deserialize;

use super::graph::{NODE_H, NODE_W, shorten};
use super::ideas_view::{link_label, stage_label};
use super::view::{Frame, layout};
use super::{PageResult, no_store, ok};

/// Wide enough for the word of a link between two columns.
const GAP_X: i64 = 128;
const GAP_Y: i64 = 22;
const PAD: i64 = 16;
/// How far an arrow that does not go left to right swings out to the right.
const LOOP: i64 = 96;

const STAGES: [Stage; 9] = [
    Stage::Draft,
    Stage::Proposed,
    Stage::Approved,
    Stage::Planning,
    Stage::NeedsAnswers,
    Stage::BreakdownProposed,
    Stage::InDelivery,
    Stage::Done,
    Stage::Dropped,
];

#[derive(Deserialize)]
pub(super) struct GraphQuery {
    stage: Option<String>,
}

struct IdeaGraph {
    user: User,
    project: Project,
    stage: Option<Stage>,
    /// The ideas the filter lets through, by number.
    ideas: Vec<Idea>,
    /// The links with both ends shown.
    links: Vec<IdeaLink>,
    /// Links from a shown idea to one the filter hides.
    hidden_links: usize,
}

fn load(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    stage: Option<Stage>,
) -> Result<IdeaGraph, StoreError> {
    let project = projects::get_project(conn, key)?;
    let mut shown = ideas::list_ideas(conn, key)?;
    shown.retain(|idea| stage.is_none_or(|wanted| idea.stage == wanted));
    shown.sort_by_key(|idea| idea.number);
    let has = |number: i64| shown.iter().any(|idea| idea.number == number);
    let mut links = Vec::new();
    let mut hidden_links = 0;
    for link in ideas::list_links(conn, key)? {
        match (has(link.from), has(link.to)) {
            (true, true) => links.push(link),
            (false, false) => {}
            _ => hidden_links += 1,
        }
    }
    Ok(IdeaGraph {
        user: store_auth::get_user(conn, principal.user_id)?,
        project,
        stage,
        ideas: shown,
        links,
        hidden_links,
    })
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<GraphQuery>,
) -> PageResult {
    // An unknown or empty stage shows every idea.
    let stage = query.stage.as_deref().and_then(Stage::parse);
    let data = store
        .read(move |c| load(c, &principal, &key, stage))
        .await?;
    Ok(no_store(ok(view(&data))))
}

// ---- layout ----

/// The column of each idea: an arrow goes one column right where it can. Links
/// of different kinds may form a loop, so a column never passes the number of
/// ideas. A conflict has no direction and moves nothing.
fn columns(numbers: &[i64], links: &[IdeaLink]) -> Vec<usize> {
    let at = |number: i64| numbers.iter().position(|n| *n == number);
    let arrows: Vec<(usize, usize)> = links
        .iter()
        .filter(|link| !link.kind.is_symmetric())
        .filter_map(|link| Some((at(link.from)?, at(link.to)?)))
        .collect();
    let mut column = vec![0; numbers.len()];
    for _ in 0..numbers.len() {
        let mut moved = false;
        for &(from, to) in &arrows {
            let next = column[from] + 1;
            if column[to] < next && next < numbers.len() {
                column[to] = next;
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    column
}

/// The top left corner of each box; inside a column the numbers go down.
fn place(columns: &[usize]) -> Vec<(i64, i64)> {
    let mut filled = vec![0i64; columns.len()];
    columns
        .iter()
        .map(|&column| {
            let row = filled[column];
            filled[column] += 1;
            (
                PAD + column as i64 * (NODE_W + GAP_X),
                PAD + row * (NODE_H + GAP_Y),
            )
        })
        .collect()
}

/// The path of a link between two boxes, and where its word goes.
fn edge_path(from: (i64, i64), to: (i64, i64)) -> (String, i64, i64) {
    let (x1, y1) = (from.0 + NODE_W, from.1 + NODE_H / 2);
    let y2 = to.1 + NODE_H / 2;
    let label_y = (y1 + y2) / 2 - 4;
    if to.0 > from.0 {
        let x2 = to.0;
        let swing = (x2 - x1) / 2;
        let path = format!(
            "M{x1} {y1} C{} {y1} {} {y2} {x2} {y2}",
            x1 + swing,
            x2 - swing
        );
        (path, (x1 + x2) / 2, label_y)
    } else {
        // Leave and enter on the right, so the arrow misses the boxes.
        let x2 = to.0 + NODE_W;
        let right = x1.max(x2);
        let out = right + LOOP;
        let path = format!("M{x1} {y1} C{out} {y1} {out} {y2} {x2} {y2}");
        (path, right + LOOP * 3 / 4, label_y)
    }
}

// ---- view ----

fn stage_class(stage: Stage) -> &'static str {
    match stage {
        Stage::Draft | Stage::Proposed => "gnode gs-todo",
        Stage::Approved
        | Stage::Planning
        | Stage::NeedsAnswers
        | Stage::BreakdownProposed
        | Stage::InDelivery => "gnode gs-started",
        Stage::Done => "gnode gs-done",
        Stage::Dropped => "gnode gs-canceled",
    }
}

/// "conflicts with" reads the same in both directions, the others do not.
fn word(kind: LinkKind) -> String {
    link_label(kind, true).to_lowercase()
}

fn drawing(data: &IdeaGraph) -> Markup {
    let key = &data.project.key;
    let numbers: Vec<i64> = data.ideas.iter().map(|idea| idea.number).collect();
    let column = columns(&numbers, &data.links);
    let places = place(&column);
    let at = |number: i64| numbers.iter().position(|n| *n == number);
    let right = places.iter().map(|p| p.0 + NODE_W).max().unwrap_or(0);
    let bottom = places.iter().map(|p| p.1 + NODE_H).max().unwrap_or(0);
    let (width, height) = (right + LOOP + PAD, bottom + PAD);
    let label = format!(
        "Idea graph of {key}: {} ideas, {} links",
        data.ideas.len(),
        data.links.len()
    );
    html! {
        svg.depgraph xmlns="http://www.w3.org/2000/svg"
            viewBox={ "0 0 " (width) " " (height) }
            width=(width) height=(height)
            data-width=(width) data-height=(height)
            role="group" aria-label=(label) {
            defs {
                marker #ig-arrow viewBox="0 0 10 10" refX="9" refY="5"
                    markerWidth="8" markerHeight="8" orient="auto" {
                    path.garrow d="M0 0L10 5L0 10z" {}
                }
            }
            g.gedges {
                @for link in &data.links {
                    @if let (Some(from), Some(to)) = (at(link.from), at(link.to)) {
                        @let (path, x, y) = edge_path(places[from], places[to]);
                        @let conflict = link.kind.is_symmetric();
                        path class=(if conflict { "gedge gedge-conflict" } else { "gedge" })
                            d=(path)
                            marker-end=[(!conflict).then_some("url(#ig-arrow)")] {
                            title { "#" (link.from) " " (word(link.kind)) " #" (link.to) }
                        }
                        text.gedge-label x=(x) y=(y) text-anchor="middle" { (word(link.kind)) }
                    }
                }
            }
            g.gnodes {
                @for (idea, &(x, y)) in data.ideas.iter().zip(&places) {
                    @let stage = stage_label(idea.stage);
                    a class=(stage_class(idea.stage))
                        href={ "/p/" (key) "/ideas/" (idea.number) }
                        aria-label={ "Idea " (idea.number) " " (idea.title) ", " (stage) } {
                        title { "#" (idea.number) " " (idea.title) " (" (stage) ")" }
                        rect x=(x) y=(y) width=(NODE_W) height=(NODE_H) rx="8" {}
                        text.gid x=(x + 10) y=(y + 20) { "#" (idea.number) }
                        text.gword x=(x + NODE_W - 10) y=(y + 20) text-anchor="end" { (stage) }
                        text.gtitle x=(x + 10) y=(y + 40) { (shorten(&idea.title)) }
                    }
                }
            }
        }
    }
}

fn view(data: &IdeaGraph) -> Markup {
    let key = &data.project.key;
    let title = format!("Idea graph of {key}");
    let mut frame = Frame::new(&title, "idea-graph");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let title_of = |number: i64| {
        data.ideas
            .iter()
            .find(|idea| idea.number == number)
            .map_or("", |idea| idea.title.as_str())
    };
    layout(
        &frame,
        html! {
            article.page.graph-page.idea-page {
                p { a href={ "/p/" (key) "/ideas" } { "All ideas" } }
                h1 { "Idea graph" }
                p.hint {
                    "Each box is an idea. An arrow reads from the box at its tail to the one at its head, "
                    "for example \u{201c}depends on\u{201d}. A dashed line without a head is a conflict."
                }
                form.search-filters.graph-filters.surface-list method="get" action={ "/p/" (key) "/ideas/graph" }
                    role="search" aria-label="Filter the idea graph" {
                    div.field {
                        label for="graph-stage" { "Stage" }
                        select #graph-stage name="stage" {
                            option value="" selected[data.stage.is_none()] { "All stages" }
                            @for stage in STAGES {
                                option value=(stage.as_str()) selected[data.stage == Some(stage)] {
                                    (stage_label(stage))
                                }
                            }
                        }
                    }
                    button.btn data-variant="primary" type="submit" { "Apply" }
                    @if data.stage.is_some() {
                        a.btn data-variant="outline" href={ "/p/" (key) "/ideas/graph" } { "Clear" }
                    }
                }
                @if data.ideas.is_empty() {
                    p.empty {
                        @if data.stage.is_some() {
                            "No ideas are in this stage."
                        } @else {
                            "This project has no ideas yet."
                        }
                    }
                } @else {
                    p.graph-summary {
                        "Ideas: " (data.ideas.len()) ", links: " (data.links.len()) "."
                        @if data.hidden_links > 0 {
                            " Links to ideas the filter hides: " (data.hidden_links) "."
                        }
                    }
                    div.graph-view data-graph-view {
                        div.button-group.graph-tools role="group" aria-label="Zoom" {
                            button.btn data-variant="outline" data-size="icon" type="button" data-graph-zoom="out" aria-label="Zoom out" { "\u{2212}" }
                            button.btn data-variant="outline" data-size="icon" type="button" data-graph-zoom="in" aria-label="Zoom in" { "+" }
                            button.btn data-variant="outline" type="button" data-graph-zoom="fit" { "Fit width" }
                            button.btn data-variant="outline" type="button" data-graph-zoom="reset" { "100%" }
                        }
                        div.graph-scroll.surface-canvas tabindex="0" role="region" aria-label="Idea graph, scrollable" {
                            (drawing(data))
                        }
                    }
                    @if !data.links.is_empty() {
                        h2 { "Links" }
                        ul.idea-graph-links {
                            @for link in &data.links {
                                li {
                                    a href={ "/p/" (key) "/ideas/" (link.from) } {
                                        "#" (link.from) " " (title_of(link.from))
                                    }
                                    " " (word(link.kind)) " "
                                    a href={ "/p/" (key) "/ideas/" (link.to) } {
                                        "#" (link.to) " " (title_of(link.to))
                                    }
                                }
                            }
                        }
                    }
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(kind: LinkKind, from: i64, to: i64) -> IdeaLink {
        IdeaLink {
            id: from * 100 + to,
            kind,
            from,
            to,
        }
    }

    #[test]
    fn arrows_go_right_and_a_conflict_moves_nothing() {
        let links = [
            link(LinkKind::DependsOn, 1, 2),
            link(LinkKind::Refines, 2, 3),
            link(LinkKind::ConflictsWith, 3, 4),
        ];
        let column = columns(&[1, 2, 3, 4], &links);
        assert_eq!(column, [0, 1, 2, 0]);
        let places = place(&column);
        assert_eq!(places[0].0, places[3].0);
        assert!(places[0].1 < places[3].1);
    }

    #[test]
    fn a_loop_of_different_kinds_still_ends() {
        let links = [
            link(LinkKind::DependsOn, 1, 2),
            link(LinkKind::PartOf, 2, 1),
        ];
        let column = columns(&[1, 2], &links);
        assert!(column.iter().all(|c| *c < 2), "{column:?}");
    }
}
