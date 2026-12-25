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
use super::workflow_editor_view::ICON_BACK;
use super::{encode_component, html_response, listing, shell};
use crate::routes::ApiError;

/// The form sends both fields, the unused one empty; opened without any, the
/// page asks for nothing.
#[derive(Deserialize)]
pub(super) struct TryQuery {
    issue: Option<String>,
    event: Option<String>,
}

impl TryQuery {
    fn issue(&self) -> &str {
        self.issue.as_deref().unwrap_or("").trim()
    }

    fn event(&self) -> &str {
        self.event.as_deref().unwrap_or("").trim()
    }
}

struct Data {
    user: User,
    project: Project,
    workflow: Workflow,
}

fn invalid(message: String) -> ApiError {
    ApiError::from(StoreError::from(aurora_store::Rejection::Invalid(message)))
}

fn number(text: &str, what: &str) -> Result<Option<i64>, ApiError> {
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| invalid(format!("{what} is not a number: {text}")))
}

/// An issue as people write it: `12`, `#12` or `WEB-12`.
fn issue_number<'a>(text: &'a str, key: &str) -> &'a str {
    let text = text.strip_prefix('#').unwrap_or(text);
    match text.split_once('-') {
        Some((of, number)) if of.eq_ignore_ascii_case(key) => number,
        _ => text,
    }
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
    let mut result = None;
    if query.issue.is_some() || query.event.is_some() {
        let tried = async {
            let issue = issue_number(query.issue(), &key);
            let request = DryRunRequest {
                workflow: Some(name),
                definition: None,
                link: None,
                event_id: number(query.event(), "The event")?,
                issue: number(issue, "The issue")?,
            };
            if request.event_id.is_none() && request.issue.is_none() {
                return Err(invalid("Give an issue number to try.".into()));
            }
            let at = key.clone();
            Ok::<_, ApiError>(
                store
                    .read(move |c| workflow_engine::dry_run(c, &principal, &at, request))
                    .await?,
            )
        };
        result = Some(tried.await);
    }
    let (status, refused) = match &result {
        Some(Err(err)) => (err.status(), Some(refusal(err, &query, &key))),
        _ => (StatusCode::OK, None),
    };
    let run = result.and_then(Result::ok);
    Ok(html_response(
        status,
        view(&data, &query, refused.as_deref(), run.as_ref()),
    ))
}

/// Says which number was not found.
fn refusal(err: &ApiError, query: &TryQuery, key: &str) -> String {
    if err.status() != StatusCode::NOT_FOUND {
        return err.message().to_string();
    }
    if query.event().is_empty() {
        let number = issue_number(query.issue(), key);
        format!("There is no issue {key}-{number}.")
    } else {
        "No such event or issue in this project.".to_string()
    }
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

fn view(data: &Data, query: &TryQuery, refused: Option<&str>, run: Option<&DryRun>) -> Markup {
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
            section.page.projects-page.list-page.wf-dry-run {
                a.wf-back href=(back) { (shell::icon(ICON_BACK)) (name) }
                (listing::head("What would this do?", Some(html! {
                    "Tries the actions of the saved workflow and changes nothing."
                }), html! {}))
                (flash(None, refused))
                form method="get" action={ (back) "/test" } {
                    section.card.dash-card.set-card {
                        section {
                            div.field {
                                label.label for="dry-issue" { "Issue number" }
                                input.input #dry-issue type="text" name="issue"
                                    value=(query.issue()) aria-describedby="dry-issue-hint";
                                p.hint #dry-issue-hint {
                                    "Such as 12 or " (key) "-12. Each action is tried as if its \
                                     event had just happened to this issue."
                                }
                            }
                            details open[!query.event().is_empty()] {
                                summary { "Try a past event instead" }
                                div.field {
                                    label.label for="dry-event" { "Event number" }
                                    input.input #dry-event type="text" inputmode="numeric"
                                        name="event" value=(query.event())
                                        aria-describedby="dry-event-hint";
                                    p.hint #dry-event-hint {
                                        "The id of an event in " code { "/api/v1/events" } "."
                                    }
                                }
                            }
                        }
                        footer { button.btn type="submit" { "Try" } }
                    }
                }
                @if let Some(run) = run {
                    @for note in &run.notes { p role="status" { (note) } }
                    @for link in &run.links { (block(link)) }
                }
            }
        },
    )
}
