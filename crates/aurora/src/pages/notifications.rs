//! The "Notifications" page and the unread count in the navigation. Marking
//! them read is a plain form, so it works without the script.

use std::future::Future;

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::notifications::{self, Notification};
use aurora_store::{Store, now_millis};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::time::when_tag;
use super::view::{Frame, layout, run_variant};
use super::{html_response, no_store};
use super::{listing, shell};
use crate::routes::ApiError;

tokio::task_local! {
    static UNREAD: i64;
}

/// The unread count of the person the page is being built for.
pub(super) fn unread() -> i64 {
    UNREAD.try_with(|count| *count).unwrap_or_default()
}

/// Runs `page` with `count` as [`unread`].
pub(super) async fn with<F: Future>(count: i64, page: F) -> F::Output {
    UNREAD.scope(count, page).await
}

/// The group a kind is filtered by, its word, its icon and its tile colour.
fn kind_parts(n: &Notification) -> (&'static str, &'static str, &'static str, usize) {
    match n.kind.as_str() {
        "workflow_limit" => ("workflow", "Workflow limit", listing::ICON_WARN, 6),
        "workflow_paused" => ("workflow", "Workflow paused", listing::ICON_PAUSE, 2),
        "confirmation" => ("workflow", "Confirmation", listing::ICON_HAND, 2),
        "triage_stuck" => ("card", "Waiting for triage", listing::ICON_INBOX, 6),
        "removal_reminder" => ("card", "Removal request", listing::ICON_TRASH, 6),
        "idea_questions" => ("idea", "Planning questions", listing::ICON_IDEA, 4),
        "idea_breakdown" => ("idea", "Initiative breakdown", listing::ICON_IDEA, 4),
        "review_comment" => ("card", "Review comment", listing::ICON_EYE, 4),
        "mention" => ("card", "Mention", listing::ICON_INBOX, 4),
        _ => {
            let hue = match n.outcome.map(|o| run_variant(o.as_str())) {
                Some("destructive") => 3,
                Some("secondary") => 1,
                _ => 2,
            };
            ("run", "Run", listing::ICON_PLAY, hue)
        }
    }
}

fn row(n: &Notification) -> Markup {
    let (group, word, icon, hue) = kind_parts(n);
    let unread = n.read_at.is_none();
    let link = n
        .issue
        .rsplit_once('-')
        .map(|(key, number)| match n.run_id {
            Some(run) => (
                format!("/p/{key}/runs/{run}"),
                format!("Run {run} of {}", n.issue),
            ),
            None if n.kind == "review_comment" => (
                format!("/p/{key}/{number}/changes#change-comments"),
                format!("Review of {}", n.issue),
            ),
            None => (format!("/p/{key}/{number}"), n.issue.clone()),
        });
    let reason = n.reason.as_deref().unwrap_or_default();
    let title = link.as_ref().map_or(word, |(_, text)| text.as_str());
    html! {
        article.item.note-row data-variant="outline" data-unread[unread]
            data-read=(if unread { "no" } else { "yes" }) data-kind=(group)
            data-filter=(format!("{title} {word} {reason}").to_lowercase()) {
            figure { (listing::tile(hue, icon)) }
            section {
                h2 {
                    @if let Some((href, text)) = &link {
                        a.run-link[n.run_id.is_some()] href=(href) { (text) }
                    } @else {
                        (word)
                    }
                    @if let Some(outcome) = n.outcome {
                        span.badge data-variant=(run_variant(outcome.as_str()))
                            data-outcome=(outcome.as_str()) {
                            (outcome.label())
                        }
                    } @else if link.is_some() {
                        span.badge data-variant="outline" { (word) }
                    }
                    @if unread { span.sr-only { " (unread)" } }
                }
                @if !reason.is_empty() { p { (reason) } }
            }
            aside {
                span.meta { (when_tag(n.created)) }
                @if unread { span.unread-dot aria-hidden="true" {} }
            }
        }
    }
}

fn filter_menu() -> Markup {
    let icon = |path: &str, text: &str| html! { (shell::icon(path)) (text) };
    listing::rules_menu(
        "note-filter",
        "Show",
        &[
            (
                "State",
                vec![(
                    "read",
                    "no".to_string(),
                    html! { span.unread-dot aria-hidden="true" {} "Unread only" },
                )],
            ),
            (
                "Kind",
                vec![
                    ("kind", "run".into(), icon(listing::ICON_PLAY, "Runs")),
                    (
                        "kind",
                        "workflow".into(),
                        icon(listing::ICON_FLOW, "Workflows"),
                    ),
                    ("kind", "card".into(), icon(listing::ICON_INBOX, "Cards")),
                    (
                        "kind",
                        "idea".into(),
                        icon(listing::ICON_IDEA, "Initiatives"),
                    ),
                ],
            ),
        ],
    )
}

fn view(user: &User, list: &[Notification]) -> Markup {
    let mut frame = Frame::new("Notifications", "notifications");
    frame.user = Some(user);
    let newest_unread = list.iter().find(|n| n.read_at.is_none()).map(|n| n.id);
    let unread = list.iter().filter(|n| n.read_at.is_none()).count();
    let summary =
        (!list.is_empty()).then(|| html! { (unread) " unread · " (list.len()) " in all" });
    let tools = html! {
        @if !list.is_empty() {
            (listing::filter("Filter notifications", "Filter notifications by card or text"))
            (filter_menu())
        }
        @if let Some(up_to) = newest_unread {
            form method="post" action="/notifications" data-busy="Saving\u{2026}" {
                input type="hidden" name="request_id" value=(fresh_request_id());
                input type="hidden" name="up_to" value=(up_to);
                button.btn data-variant="outline" type="submit" {
                    (shell::icon(listing::ICON_CHECK_ALL)) "Mark all as read"
                }
            }
        }
    };
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.narrow-page #list-page {
                (listing::head("Notifications", summary, tools))
                @if list.is_empty() {
                    div.empty {
                        header {
                            figure { (shell::icon(listing::ICON_BELL)) }
                            h2 { "You're all caught up" }
                            p {
                                "No notifications yet. Runs that end, workflows that pause and "
                                "cards that wait for a person show up here."
                            }
                        }
                    }
                } @else {
                    // The script sorts the rows into Today, Yesterday and Earlier.
                    div.item-group #note-list { @for n in list { (row(n)) } }
                    (listing::none_found("notification", "Try other words, or clear the filter."))
                }
            }
        },
    )
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> Result<Response, ApiError> {
    let id = principal.user_id;
    let (user, list) = store
        .read(move |c| Ok((store_auth::get_user(c, id)?, notifications::list(c, id)?)))
        .await?;
    Ok(no_store(html_response(StatusCode::OK, view(&user, &list))))
}

#[derive(Deserialize)]
pub(super) struct ReadForm {
    up_to: i64,
    request_id: Option<String>,
}

pub(super) async fn mark_read(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ReadForm>,
) -> Result<Response, ApiError> {
    let user = principal.user_id;
    let up_to = form.up_to;
    apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[b"notifications", up_to.to_string().as_bytes()],
        move |tx| notifications::mark_read(tx, now_millis(), user, up_to).map(|_| ()),
    )
    .await?;
    Ok(Redirect::to("/notifications").into_response())
}
