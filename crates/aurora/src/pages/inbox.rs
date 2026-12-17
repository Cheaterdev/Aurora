//! The "Inbox" page and the count beside it in the navigation: every open
//! decision that waits for a person, grouped by project and kind. The filters
//! are a plain form, so the page works without the script.

use std::future::Future;

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::inbox::{self, Kind, Ranked, Signal, SubjectKind};
use aurora_store::{Store, now_millis, projects};
use axum::Extension;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use maud::{Markup, html};
use serde::Deserialize;

use super::forms::empty_box;
use super::time::when_tag;
use super::view::{Frame, layout};
use super::{html_response, listing, no_store};
use crate::routes::ApiError;

tokio::task_local! {
    static WAITING: i64;
}

/// The inbox count of the page being built.
pub(super) fn waiting() -> i64 {
    WAITING.try_with(|count| *count).unwrap_or_default()
}

/// Runs `page` with `count` as [`waiting`].
pub(super) async fn with<F: Future>(count: i64, page: F) -> F::Output {
    WAITING.scope(count, page).await
}

/// The kind's name, its group heading, its icon and its tile colour.
fn kind_parts(kind: Kind) -> (&'static str, &'static str, &'static str, usize) {
    match kind {
        Kind::Confirmation => ("Confirmation", "To confirm", listing::ICON_HAND, 2),
        Kind::NeedsPerson => (
            "Needs a person",
            "Runs that need a person",
            listing::ICON_AT,
            3,
        ),
        Kind::LinkConfirmation => (
            "Link to confirm",
            "Workflow links to confirm",
            listing::ICON_FLOW,
            2,
        ),
        Kind::WorkflowLimit => (
            "Workflow limit",
            "Workflows waiting at a limit",
            listing::ICON_WARN,
            6,
        ),
        Kind::Held => ("Held", "Held cards", listing::ICON_PAUSE, 1),
        Kind::IdeaQuestions => (
            "Idea questions",
            "Ideas with open questions",
            listing::ICON_IDEA,
            4,
        ),
        Kind::IdeaBreakdown => (
            "Idea breakdown",
            "Ideas with a proposed breakdown",
            listing::ICON_IDEA,
            4,
        ),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct Params {
    project: Option<String>,
    kind: Option<String>,
}

struct Filter {
    project: Option<String>,
    /// The text as given, so an unknown kind matches nothing rather than all.
    kind: Option<String>,
}

impl Filter {
    fn of(params: Params) -> Filter {
        let given = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Filter {
            project: given(params.project),
            kind: given(params.kind),
        }
    }

    fn is_empty(&self) -> bool {
        self.project.is_none() && self.kind.is_none()
    }

    fn keeps(&self, item: &Ranked) -> bool {
        self.project
            .as_ref()
            .is_none_or(|p| *p == item.item.project)
            && self.kind.as_ref().is_none_or(|k| {
                Kind::parse(k).is_some_and(|k| item.item.signals.iter().any(|s| s.kind == k))
            })
    }
}

struct Data {
    user: User,
    /// Every project: key and name.
    projects: Vec<(String, String)>,
    /// Every item before filtering, in the inbox's order.
    all: usize,
    filter: Filter,
    /// The items the filter keeps, in the inbox's order.
    items: Vec<Ranked>,
}

/// Where a signal's evidence is: its run, else the card or idea.
fn evidence(project: &str, item_link: &str, signal: &Signal) -> (String, String) {
    match signal.run_id {
        Some(run) => (format!("/p/{project}/runs/{run}"), format!("Run {run}")),
        None => (item_link.to_string(), "Open".to_string()),
    }
}

fn row(ranked: &Ranked) -> Markup {
    let item = &ranked.item;
    let (word, _, icon, hue) = kind_parts(item.kind);
    let what = match item.subject {
        SubjectKind::Card => "card",
        SubjectKind::Idea => "idea",
    };
    let first = item.signals.first();
    // The heading opens the card or idea; a run is the evidence of its own.
    let extra_evidence = item.signals.len() > 1 || first.is_some_and(|s| s.run_id.is_some());
    html! {
        article.item.inbox-item data-variant="outline" data-kind=(item.kind.as_str())
            data-subject=(what) {
            figure { (listing::tile(hue, icon)) }
            section {
                h4 {
                    a href=(item.link) {
                        span.ident { (item.label) } " " (item.title)
                    }
                    span.badge data-variant="outline" { (word) }
                }
                p { (item.reason) }
                p.meta {
                    span { "Holds up: " (item.blocks) }
                    @if ranked.blocked_cards > 0 {
                        span.chip.chip-blocked {
                            (listing::count(
                                usize::try_from(ranked.blocked_cards).unwrap_or(usize::MAX),
                                "open card waits on it",
                                "open cards wait on it",
                            ))
                        }
                    }
                }
                @if extra_evidence {
                    ul.inbox-evidence aria-label={ "Evidence for " (item.label) } {
                        @for signal in &item.signals {
                            @let (href, text) = evidence(&item.project, &item.link, signal);
                            li {
                                span.badge data-variant="secondary" { (kind_parts(signal.kind).0) }
                                " " (signal.reason) " "
                                a href=(href) { (text) }
                                " "
                                span.meta { (when_tag(signal.since)) }
                            }
                        }
                    }
                }
            }
            aside {
                span.meta { "Waiting since " (when_tag(item.since)) }
            }
        }
    }
}

/// The items of one project, by kind in the order of urgency. With a kind
/// chosen in the filter, every item is under that kind, which may be one of
/// its other signals.
fn project_group(key: &str, name: Option<&str>, items: &[&Ranked], chosen: Option<Kind>) -> Markup {
    let group_of = |r: &Ranked| chosen.unwrap_or(r.item.kind);
    let heading = format!("inbox-{key}");
    html! {
        section.inbox-project aria-labelledby=(heading) {
            h2 #(heading) {
                span.ident { (key) }
                @if let Some(name) = name { " " (name) }
                " "
                span.badge data-variant="secondary" {
                    (items.len()) span.sr-only { " waiting" }
                }
            }
            @for kind in Kind::ALL {
                @let of_kind: Vec<&&Ranked> = items.iter().filter(|r| group_of(r) == kind).collect();
                @if !of_kind.is_empty() {
                    @let id = format!("inbox-{key}-{}", kind.as_str());
                    section.inbox-kind aria-labelledby=(id) {
                        h3 #(id) { (kind_parts(kind).1) " (" (of_kind.len()) ")" }
                        div.item-group {
                            @for ranked in of_kind { (row(ranked)) }
                        }
                    }
                }
            }
        }
    }
}

fn filters(data: &Data) -> Markup {
    let filter = &data.filter;
    html! {
        form.search-filters.surface-list.inbox-filters method="get" action="/inbox" {
            div.field {
                label.label for="inbox-project" { "Project" }
                select.select #inbox-project name="project" {
                    option value="" selected[filter.project.is_none()] { "All projects" }
                    @for (key, name) in &data.projects {
                        option value=(key) selected[filter.project.as_deref() == Some(key.as_str())] {
                            (key) " " (name)
                        }
                    }
                }
            }
            div.field {
                label.label for="inbox-kind" { "Kind" }
                select.select #inbox-kind name="kind" {
                    option value="" selected[filter.kind.is_none()] { "Every kind" }
                    @for kind in Kind::ALL {
                        option value=(kind.as_str())
                            selected[filter.kind.as_deref() == Some(kind.as_str())] {
                            (kind_parts(kind).0)
                        }
                    }
                }
            }
            button.btn data-variant="primary" type="submit" { "Show" }
            @if !filter.is_empty() {
                a.btn data-variant="ghost" href="/inbox" { "Clear filters" }
            }
        }
    }
}

fn view(data: &Data) -> Markup {
    let mut frame = Frame::new("Inbox", "inbox");
    frame.user = Some(&data.user);
    let summary = html! {
        @if data.all == 0 {
            "Decisions that wait for a person."
        } @else {
            (listing::count(data.all, "item waits", "items wait"))
            " · the one holding up the most open cards first, then the oldest"
        }
    };
    // Projects in key order; inside each, the items keep the inbox's order.
    let mut keys: Vec<&str> = data.items.iter().map(|r| r.item.project.as_str()).collect();
    keys.sort_unstable();
    keys.dedup();
    let name_of = |key: &str| {
        data.projects
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, name)| name.as_str())
    };
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.narrow-page.inbox-page #list-page {
                (listing::head("Inbox", Some(summary), html! {}))
                @if data.all == 0 {
                    (empty_box(html! {
                        "Nothing waits for a person. Cards to confirm, runs that need an "
                        "answer, workflow stops, held cards and ideas with questions or a "
                        "proposed breakdown show up here."
                    }))
                } @else {
                    (filters(data))
                    @if data.items.is_empty() {
                        div role="status" {
                            (empty_box(html! {
                                "Nothing matches these filters. "
                                a href="/inbox" { "Show everything" } "."
                            }))
                        }
                    } @else {
                        @for key in keys {
                            @let items: Vec<&Ranked> =
                                data.items.iter().filter(|r| r.item.project == key).collect();
                            (project_group(key, name_of(key), &items,
                                data.filter.kind.as_deref().and_then(Kind::parse)))
                        }
                    }
                }
            }
        },
    )
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(params): Query<Params>,
) -> Result<Response, ApiError> {
    let id = principal.user_id;
    let filter = Filter::of(params);
    let data = store
        .read(move |c| {
            // Pages are for people, who may read every project.
            let all = inbox::ranked(c, now_millis(), None)?;
            let projects = projects::list_projects(c)?
                .into_iter()
                .map(|p| (p.key, p.name))
                .collect();
            let count = all.len();
            let items = all.into_iter().filter(|r| filter.keeps(r)).collect();
            Ok(Data {
                user: store_auth::get_user(c, id)?,
                projects,
                all: count,
                filter,
                items,
            })
        })
        .await?;
    Ok(no_store(html_response(StatusCode::OK, view(&data))))
}
