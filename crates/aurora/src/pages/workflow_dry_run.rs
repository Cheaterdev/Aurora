//! "What would this do": the action blocks of a saved workflow tried against an
//! issue or an event. A plain GET form, since nothing is changed.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::projects::{self, Project};
use aurora_store::workflow_engine::{self, BlockRun, DryRun, DryRunRequest, Planned};
use aurora_store::workflows::{self, Workflow};
use aurora_store::{Store, StoreError};
use axum::Extension;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use maud::{Markup, html};
use serde::Deserialize;

use super::forms::flash;
use super::view::{Frame, layout};
use super::{encode_component, html_response};
use crate::routes::ApiError;

/// The form sends both fields, the unused one empty.
#[derive(Deserialize)]
pub(super) struct TryQuery {
    #[serde(default)]
    issue: String,
    #[serde(default)]
    event: String,
}

struct Data {
    user: User,
    project: Project,
    workflow: Workflow,
}

fn number(text: &str, what: &str) -> Result<Option<i64>, ApiError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| {
        ApiError::from(StoreError::from(aurora_store::Rejection::Invalid(format!(
            "{what} is not a number"
        ))))
    })
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    Query(query): Query<TryQuery>,
) -> Result<Response, ApiError> {
    let (at, which) = (key.clone(), name.clone());
    let data = store
        .read(move |c| {
            Ok(Data {
                workflow: workflows::get_workflow(c, &principal, &at, &which)?,
                user: store_auth::get_user(c, principal.user_id)?,
                project: projects::get_project(c, &at)?,
            })
        })
        .await?;
    let asked = !query.issue.trim().is_empty() || !query.event.trim().is_empty();
    let mut result = None;
    if asked {
        let tried = async {
            let request = DryRunRequest {
                workflow: Some(name),
                definition: None,
                link: None,
                event_id: number(&query.event, "the event")?,
                issue: number(&query.issue, "the issue")?,
            };
            Ok::<_, ApiError>(
                store
                    .read(move |c| workflow_engine::dry_run(c, &principal, &key, request))
                    .await?,
            )
        };
        result = Some(tried.await);
    }
    let status = match &result {
        Some(Err(err)) => err.status(),
        _ => StatusCode::OK,
    };
    Ok(html_response(status, view(&data, &query, result.as_ref())))
}

fn planned(action: &Planned) -> Markup {
    html! {
        li data-block=(action.block) {
            (action.words)
            @if let Some(text) = &action.rendered {
                blockquote data-rendered { (text) }
            }
            @if action.requires_confirmation {
                p.meta { "A person has to confirm it first." }
            }
            @if action.settle_seconds > 0 {
                p.meta { "It waits " (action.settle_seconds) " seconds first." }
            }
        }
    }
}

fn block(run: &BlockRun) -> Markup {
    html! {
        article.card data-link=(run.link) data-matches=(run.matches) {
            header {
                h3 { (run.link) " " span.badge data-variant=(if run.matches { "secondary" } else { "outline" }) {
                    (if run.matches { "would act" } else { "would not act" })
                } }
            }
            section {
                @for note in &run.notes { p { (note) } }
                @if !run.actions.is_empty() {
                    ol { @for action in &run.actions { (planned(action)) } }
                }
            }
        }
    }
}

fn view(data: &Data, query: &TryQuery, result: Option<&Result<DryRun, ApiError>>) -> Markup {
    let key = &data.project.key;
    let name = &data.workflow.definition.name;
    let back = format!("/p/{key}/workflows/{}", encode_component(name));
    let title = format!("Dry run of {name}");
    let mut frame = Frame::new(&title, "workflows");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    layout(
        &frame,
        html! {
            section.page.wf-dry-run {
                a.wf-back href=(back) { (name) }
                h1 { "What would this do?" }
                p.hint {
                    "Tries the action blocks of the saved workflow and changes nothing. Give an \
                     issue, taken as if each block's event had just happened to it, or the number \
                     of an event."
                }
                @if let Some(Err(err)) = result {
                    (flash(None, Some(err.message())))
                }
                form method="get" action={ (back) "/test" } {
                    div.field {
                        label for="dry-issue" { "Issue number" }
                        input.input #dry-issue type="number" min="1" name="issue" value=(query.issue);
                    }
                    div.field {
                        label for="dry-event" { "Or event number" }
                        input.input #dry-event type="number" min="1" name="event" value=(query.event);
                    }
                    button.btn type="submit" { "Try" }
                }
                @if let Some(Ok(run)) = result {
                    @for note in &run.notes { p role="status" { (note) } }
                    @for link in &run.links { (block(link)) }
                }
            }
        },
    )
}
