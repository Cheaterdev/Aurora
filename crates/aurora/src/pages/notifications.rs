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

fn view(user: &User, list: &[Notification]) -> Markup {
    let mut frame = Frame::new("Notifications", "notifications");
    frame.user = Some(user);
    let newest_unread = list.iter().find(|n| n.read_at.is_none()).map(|n| n.id);
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Notifications" }
                p.hint { "Runs, workflow links, paused workflows and cards that are waiting for a person." }
                @if list.is_empty() {
                    p.empty { "No notifications yet." }
                } @else {
                    @if let Some(up_to) = newest_unread {
                        form method="post" action="/notifications" data-busy="Saving\u{2026}" {
                            input type="hidden" name="request_id" value=(fresh_request_id());
                            input type="hidden" name="up_to" value=(up_to);
                            button type="submit" { "Mark all as read" }
                        }
                    }
                    ul.run-list {
                        @for n in list {
                            li {
                                @if n.read_at.is_none() { strong { "New " } }
                                @if let Some(outcome) = n.outcome {
                                    span.badge data-variant=(run_variant(outcome.as_str()))
                                        data-outcome=(outcome.as_str()) {
                                        (outcome.label())
                                    }
                                } @else if n.kind == "workflow_limit" {
                                    span.chip { "Workflow limit" }
                                } @else if n.kind == "workflow_paused" {
                                    span.chip { "Workflow paused" }
                                } @else if n.kind == "triage_stuck" {
                                    span.chip { "Waiting for triage" }
                                } @else if n.kind == "removal_reminder" {
                                    span.chip { "Removal request" }
                                } @else if n.kind == "idea_questions" {
                                    span.chip { "Idea questions" }
                                } @else if n.kind == "idea_breakdown" {
                                    span.chip { "Idea breakdown" }
                                } @else {
                                    span.chip { "Confirmation" }
                                }
                                " "
                                @if let Some((key, number)) = n.issue.rsplit_once('-') {
                                    @if let Some(run) = n.run_id {
                                        a.run-link href={ "/p/" (key) "/runs/" (run) } {
                                            "Run " (run) " of " (n.issue)
                                        }
                                    } @else {
                                        a href={ "/p/" (key) "/" (number) } { (n.issue) }
                                    }
                                }
                                " "
                                span { (n.reason.as_deref().unwrap_or_default()) }
                                " "
                                span.meta { (when_tag(n.created)) }
                            }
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
