//! The server-rendered pages (everything outside `/api/v1`): sign-in and
//! first-run setup, the project list, the board, the issue page, search
//! results (`/search`), the embedded assets and the live event stream.
//!
//! Pages are plain HTML from [`view`]; the little script in
//! `assets/app.js` talks to the JSON API and re-fetches the board, activity,
//! comments and initiative fragments (`/p/{key}/board`, `/p/{key}/{n}/activity`,
//! `/p/{key}/{n}/comments`, `/p/{key}/initiatives/list`,
//! `/p/{key}/initiatives/{id}`, `/p/{key}/documents/list`,
//! `/p/{key}/documents/{id}/content`, `/dashboard/live`) when
//! `/events/stream` reports a change. Pages need the session cookie; a request
//! without one is redirected to `/sign-in` (or to `/setup` while there is no
//! owner), except fragment requests from the script, which get a 401.

mod agent_team;
mod appearance;
mod artifact_images;
mod artifact_settings;
mod artifacts_view;
mod assets;
mod automations;
mod automations_view;
mod blocks;
mod changes_view;
mod chats_view;
mod claude_form;
mod contexts;
mod cycles;
mod dashboard_view;
mod dashboards;
mod dashboards_view;
mod data;
mod diff_view;
mod document_history;
mod forms;
mod graph;
mod ideas;
mod ideas_view;
mod image_size;
mod inbox;
mod inbox_actions;
mod initiative_content;
mod keys;
mod keys_view;
mod listing;
mod mcp_allow;
mod mcp_check;
mod mcp_setup;
mod notifications;
mod plans_view;
mod project_settings;
mod project_settings_view;
mod project_teams;
mod review_threads;
mod review_view;
mod runs_view;
mod settings;
mod settings_parts;
mod settings_view;
mod shell;
mod stream;
mod team_areas;
mod team_picker;
mod teams;
mod teams_view;
mod theme;
pub(crate) mod time;
mod validation;
mod validation_view;
mod view;
mod webhooks;
mod webhooks_view;
mod window;
mod worker_program;
mod worker_window;
mod workers;
mod workers_view;
mod workflow_canvas;
mod workflow_condition;
mod workflow_dry_run;
mod workflow_editor;
mod workflow_editor_view;
mod workflow_fields;
mod workflow_import_view;
mod workflow_ops;
mod workflow_panel;
mod workflows;

use aurora_store::auth::{self as store_auth, Principal};
use aurora_store::projects::StateType;
use aurora_store::{Rejection, Store, StoreError, preferences};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Router};
use maud::Markup;
use serde::Deserialize;

use crate::auth::{self, CSRF_HEADER};
use crate::shield::Guard;

pub use settings::ServerFacts;
pub use stream::{Live, LiveControl};
pub use worker_program::WorkerProgram;

/// Everything is same-origin; no inline script or style.
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
     img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'self'; \
     frame-ancestors 'none'";

pub fn router(store: Store, live: Live) -> Router<Store> {
    let open = Router::new()
        .route("/sign-in", get(sign_in_page).post(sign_in_submit))
        .route("/setup", get(setup_page).post(setup_submit))
        .route("/assets/{name}", get(assets::serve_asset));
    let pages = Router::new()
        .route("/", get(home))
        .route("/search", get(search_page))
        .route("/appearance", get(appearance::page))
        .route("/keys", get(keys::moved))
        .route("/workers", get(workers::moved))
        .route(worker_program::DOWNLOAD_PATH, get(worker_program::download))
        // A browser can be left on the address a form posted to; opening it
        // goes to the form's tab instead of the form check refusing it.
        .route(
            "/workers/pairing-codes",
            get(|| async { Redirect::to("/settings/workers") }),
        )
        .route(
            "/settings/network/public-address",
            get(|| async { Redirect::to("/settings/network") }),
        )
        .route("/settings", get(settings::index))
        .route("/settings/teams", get(teams::page))
        .route("/settings/{tab}", get(settings::page))
        .route("/mcp-setup", get(mcp_setup::page))
        .route("/mcp-setup/status", get(mcp_setup::status))
        .route("/oauth/authorize", get(mcp_allow::page))
        .route("/notifications", get(notifications::page))
        .route("/inbox", get(inbox::page))
        .route("/dashboard", get(dashboard_page))
        .route("/dashboard/live", get(dashboard_fragment))
        .route("/runs", get(run_list_page))
        .route("/runs/live", get(run_list_fragment))
        .route("/dashboards", get(dashboards::list_page))
        .route("/dashboards/{name}", get(dashboards::view_page))
        .route("/agents", get(|| async { Redirect::to("/settings/teams") }))
        .route("/agents/{id}", get(agent_page))
        .route("/agents/claude-args", post(claude_form::compose))
        // The agent context pages are gone; old addresses lead to the team.
        .route("/agents/{id}/contexts", get(agent_page))
        .route("/agents/{id}/contexts/{*rest}", get(agent_page))
        .route("/p/{key}", get(board_page))
        .route("/p/{key}/board", get(board_fragment))
        .route("/p/{key}/initiatives", get(initiatives_page))
        .route("/p/{key}/initiatives/list", get(initiatives_fragment))
        .route("/p/{key}/initiatives/{id}", get(initiative_page))
        .route("/p/{key}/cycles", get(cycles::list_page))
        .route("/p/{key}/cycles/{id}", get(cycles::cycle_page))
        .route("/p/{key}/documents", get(documents_page))
        .route("/p/{key}/documents/list", get(documents_fragment))
        .route("/p/{key}/documents/{id}", get(document_page))
        .route("/p/{key}/documents/{id}/content", get(document_fragment))
        .route("/p/{key}/documents/{id}/history", get(history_page))
        .route(
            "/p/{key}/documents/{id}/history/{number}",
            get(revision_page),
        )
        // The ideas pages became the initiatives; old addresses lead there.
        .route("/p/{key}/ideas", get(to_initiatives))
        .route("/p/{key}/ideas/graph", get(to_initiatives))
        .route("/p/{key}/ideas/{number}", get(ideas::moved))
        .route("/p/{key}/graph", get(graph::page))
        .route("/p/{key}/settings", get(project_settings::index))
        .route("/p/{key}/settings/{section}", get(project_settings::page))
        .route(
            "/p/{key}/settings/approvers",
            get(project_settings::approvers),
        )
        .route("/p/{key}/settings/teams", get(project_teams::page))
        // The project contexts window is gone too.
        .route("/p/{key}/settings/contexts", get(project_teams::moved))
        .route(
            "/p/{key}/settings/contexts/{*rest}",
            get(project_teams::moved),
        )
        .route("/p/{key}/areas", get(project_teams::moved))
        .route("/p/{key}/contexts", get(project_teams::moved))
        .route("/p/{key}/automations", get(automations::page))
        .route("/p/{key}/settings/webhooks", get(webhooks::page))
        .route("/p/{key}/settings/webhooks/new", get(webhooks::new_page))
        .route("/p/{key}/webhooks", get(webhooks::moved))
        .route("/p/{key}/validation", get(validation::page))
        .route("/p/{key}/validation/runs", get(validation::runs_page))
        .route("/p/{key}/validation/runs/{id}", get(validation::run_page))
        .route("/p/{key}/workflows", get(workflow_editor::list))
        .route("/p/{key}/workflows/{name}", get(workflow_editor::edit_page))
        .route(
            "/p/{key}/workflows/{name}/test",
            get(workflow_dry_run::page),
        )
        .route("/p/{key}/workflow-new", get(workflow_editor::new_page))
        .route(
            "/p/{key}/workflow-import",
            get(workflow_editor::import_page),
        )
        .route("/p/{key}/runs/{id}", get(run_page))
        .route("/p/{key}/runs/{id}/live", get(run_fragment))
        .route("/p/{key}/{number}", get(issue_page))
        .route("/p/{key}/{number}/changes", get(changes_page))
        .route("/p/{key}/{number}/chats/{chat}", get(chat_fragment))
        .route("/p/{key}/{number}/artifacts", get(artifacts_page))
        .route("/p/{key}/{number}/runs", get(runs_fragment))
        .route("/p/{key}/{number}/activity", get(activity_fragment))
        .route("/p/{key}/{number}/comments", get(comments_fragment))
        .layer(middleware::from_fn_with_state(
            store.clone(),
            require_page_auth,
        ));
    let forms = Router::new()
        .route("/appearance", post(appearance::save))
        .route(
            "/settings/network/public-address",
            post(settings::save_network),
        )
        .route(
            "/settings/artifacts/limits",
            post(artifact_settings::save_limits),
        )
        .route(
            "/settings/artifacts/project",
            post(artifact_settings::save_project),
        )
        .route(
            "/settings/artifacts/threads",
            post(artifact_settings::save_threads),
        )
        .route(
            "/settings/artifacts/free",
            post(artifact_settings::free_now),
        )
        .route("/settings/mcp/check", post(settings::check_mcp))
        .route("/settings/users/agents", post(settings::create_agent_user))
        .route("/mcp-setup/connect", post(mcp_setup::install::connect))
        .route(
            "/mcp-setup/disconnect",
            post(mcp_setup::install::disconnect),
        )
        .route("/mcp-setup/open", post(mcp_setup::install::open))
        .route("/mcp-setup/script", post(mcp_setup::script))
        .route("/oauth/authorize", post(mcp_allow::answer))
        .route("/notifications", post(notifications::mark_read))
        .route("/inbox/act", post(inbox_actions::act))
        .route("/inbox/assign", post(inbox_actions::assign))
        .route("/inbox/defer", post(inbox_actions::defer))
        .route("/keys", post(keys::create))
        .route("/keys/{id}/rotate", post(keys::rotate))
        .route("/keys/{id}/revoke", post(keys::revoke))
        .route("/workers/pairing-codes", post(workers::create_pairing_code))
        .route("/workers/{id}/settings", post(workers::save_settings))
        .route("/workers/{id}/revoke", post(workers::revoke))
        .route("/settings/teams/new", post(teams::create))
        .route("/settings/teams/{id}/save", post(teams::save))
        .route("/settings/teams/{id}/members", post(teams::add_member))
        .route(
            "/settings/teams/{id}/members/{user}/remove",
            post(teams::remove_member),
        )
        .route("/settings/teams/{id}/delete", post(teams::delete))
        .route("/settings/teams/{id}/projects", post(team_areas::add))
        .route("/settings/teams/{id}/areas", post(team_areas::save))
        .route(
            "/settings/teams/{id}/areas/remove",
            post(team_areas::remove),
        )
        .route(
            "/settings/teams/{id}/areas/approve",
            post(team_areas::approve),
        )
        .route(
            "/p/{key}/{number}/changes/integrate",
            post(integrate_submit),
        )
        .route("/p/{key}/{number}/changes/override", post(override_submit))
        .route("/p/{key}/{number}/changes/decide", post(decide_submit))
        .route("/p/{key}/{number}/changes/rework", post(rework_submit))
        .route("/p/{key}/{number}/changes/comments", post(comment_submit))
        .route(
            "/p/{key}/{number}/artifacts/decide",
            post(artifact_decide_submit),
        )
        .route(
            "/p/{key}/{number}/artifacts/comments",
            post(artifact_comment_submit),
        )
        .route(
            "/p/{key}/{number}/changes/comments/{comment}",
            post(thread_submit),
        )
        .route(
            "/p/{key}/settings/approvers",
            post(project_settings::save_approver),
        )
        .route("/p/{key}/settings/teams/give", post(project_teams::give))
        .route(
            "/p/{key}/settings/teams/archive",
            post(project_teams::archive),
        )
        .route("/p/{key}/ideas/{number}/save", post(ideas::save))
        .route("/p/{key}/ideas/{number}/decide", post(ideas::decide))
        .route(
            "/p/{key}/ideas/{number}/requirements",
            post(ideas::add_requirement),
        )
        .route(
            "/p/{key}/ideas/{number}/requirements/{id}/save",
            post(ideas::save_requirement),
        )
        .route(
            "/p/{key}/ideas/{number}/requirements/{id}/status",
            post(ideas::set_status),
        )
        .route(
            "/p/{key}/ideas/{number}/requirements/{id}/move",
            post(ideas::move_requirement),
        )
        .route(
            "/p/{key}/ideas/{number}/requirements/{id}/remove",
            post(ideas::remove_requirement),
        )
        .route(
            "/p/{key}/ideas/{number}/requirements/{id}/answer",
            post(ideas::answer),
        )
        .route(
            "/p/{key}/ideas/{number}/proposal/accept",
            post(ideas::accept),
        )
        .route(
            "/p/{key}/ideas/{number}/proposal/refuse",
            post(ideas::refuse),
        )
        .route(
            "/p/{key}/ideas/{number}/plan-again",
            post(ideas::plan_again),
        )
        .route(
            "/p/{key}/ideas/{number}/open-tasks",
            post(ideas::open_tasks),
        )
        .route("/p/{key}/ideas/{number}/evaluation", post(ideas::evaluate))
        .route(
            "/p/{key}/ideas/{number}/evaluation/confirm",
            post(ideas::confirm_evaluation),
        )
        .route("/p/{key}/workflow-new", post(workflow_editor::create))
        .route("/p/{key}/workflow-import", post(workflow_editor::import))
        .route("/p/{key}/workflows/{name}", post(workflow_editor::save))
        .route(
            "/p/{key}/workflows/{name}/toggle",
            post(workflow_editor::toggle),
        )
        .route(
            "/p/{key}/validation/definitions",
            post(validation::add_definition),
        )
        .route(
            "/p/{key}/validation/definitions/{id}/save",
            post(validation::save_definition),
        )
        .route(
            "/p/{key}/validation/definitions/{id}/remove",
            post(validation::remove_definition),
        )
        .route("/p/{key}/validation/run", post(validation::run_now))
        .route("/p/{key}/settings/webhooks/new", post(webhooks::create))
        .route("/p/{key}/settings/webhooks/{id}/save", post(webhooks::save))
        .route(
            "/p/{key}/settings/webhooks/{id}/toggle",
            post(webhooks::toggle),
        )
        .route(
            "/p/{key}/settings/webhooks/{id}/rotate",
            post(webhooks::rotate),
        )
        .route("/p/{key}/settings/webhooks/{id}/ping", post(webhooks::ping))
        .route(
            "/p/{key}/settings/webhooks/{id}/deliveries/{delivery}/redeliver",
            post(webhooks::redeliver),
        )
        .route(
            "/p/{key}/{number}/firings/{id}/confirm",
            post(workflows::confirm),
        )
        .route(
            "/p/{key}/{number}/firings/{id}/reject",
            post(workflows::reject),
        )
        .route(
            "/p/{key}/{number}/firings/{id}/dismiss",
            post(workflows::dismiss),
        )
        .route(
            "/settings/teams/copies/{run}/remove",
            post(teams::remove_copy),
        )
        .layer(middleware::from_fn_with_state(
            store.clone(),
            require_form_auth,
        ));
    let events = Router::new()
        .route("/events/stream", get(stream::events_stream))
        .layer(middleware::from_fn_with_state(store, auth::require_auth));
    open.merge(pages)
        .merge(forms)
        .merge(events)
        .fallback(unknown_address)
        .layer(Extension(live))
        .layer(middleware::from_fn(theme::cookie_layer))
        .layer(middleware::map_response(security_headers))
}

async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

// ---- helpers ----

fn html_response(status: StatusCode, markup: Markup) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Html(markup.into_string()),
    )
        .into_response()
}

fn ok(markup: Markup) -> Response {
    html_response(StatusCode::OK, markup)
}

enum PageError {
    NotFound,
    Failed,
}

impl From<StoreError> for PageError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::Rejected(Rejection::NotFound(_)) => PageError::NotFound,
            other => {
                tracing::error!(error = %other, "page could not be built");
                PageError::Failed
            }
        }
    }
}

impl IntoResponse for PageError {
    fn into_response(self) -> Response {
        match self {
            PageError::NotFound => not_found(None),
            PageError::Failed => html_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                view::message(
                    "Something went wrong",
                    "The page could not be built.",
                    None,
                    None,
                ),
            ),
        }
    }
}

type PageResult = Result<Response, PageError>;

/// Marks a "Not found" page, which is built where nobody knows who asked.
#[derive(Clone, Copy)]
struct Missing;

fn not_found(user: Option<&store_auth::User>) -> Response {
    not_found_on(user, None)
}

fn not_found_on(user: Option<&store_auth::User>, board: Option<&str>) -> Response {
    let mut response = html_response(
        StatusCode::NOT_FOUND,
        view::message(
            "Not found",
            "There is nothing at this address.",
            user,
            board,
        ),
    );
    response.extensions_mut().insert(Missing);
    response
}

/// The project of an address under one of its cards, `/p/{key}/{number}…`.
fn card_project(path: &str) -> Option<String> {
    let mut parts = path.strip_prefix("/p/")?.split('/');
    let key = parts.next()?;
    parts.next()?.parse::<i64>().ok()?;
    Some(key.to_string())
}

/// Draws a "Not found" page again for the signed-in person, so it keeps the
/// sidebar. It must run inside the scopes that hold their look and unread count.
async fn in_their_shell(
    store: &Store,
    user_id: i64,
    card_of: Option<String>,
    response: Response,
) -> Response {
    if response.extensions().get::<Missing>().is_none() {
        return response;
    }
    let read = store.read(move |c| {
        let user = store_auth::get_user(c, user_id)?;
        // A missing project has no board to lead back to.
        let board = card_of.filter(|key| aurora_store::projects::get_project(c, key).is_ok());
        Ok((user, board))
    });
    match read.await {
        Ok((user, board)) => not_found_on(Some(&user), board.as_deref()),
        Err(err) => {
            tracing::warn!(error = %err, "the person could not be read");
            response
        }
    }
}

/// Only a path on this site: it starts with one `/`, has no backslash and no
/// characters a header or a browser could treat specially.
fn local_path(next: Option<&str>) -> Option<&str> {
    next.filter(|n| {
        n.starts_with('/')
            && !n.starts_with("//")
            && n.len() <= 2000
            && n.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
    })
}

pub(crate) fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A form post from another site is refused; browsers send `Origin` on posts.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let origin = origin
        .to_str()
        .ok()
        .and_then(|o| o.split_once("://"))
        .map(|(_, rest)| rest);
    matches!((origin, host), (Some(o), Some(h)) if o.eq_ignore_ascii_case(h))
}

fn forbidden_origin() -> Response {
    html_response(
        StatusCode::FORBIDDEN,
        view::message(
            "Refused",
            "This request came from another site.",
            None,
            None,
        ),
    )
}

// ---- authentication for pages ----

async fn require_page_auth(State(store): State<Store>, req: Request, next: Next) -> Response {
    page_auth(store, req, next, false).await
}

/// For plain HTML form posts, which cannot send the script's
/// `X-Requested-With` header: the session cookie alone signs them in, so the
/// request must come from this site (a browser always sends `Origin` on a
/// post; one without it is refused) and the session must be allowed to write.
async fn require_form_auth(State(store): State<Store>, req: Request, next: Next) -> Response {
    if !strict_same_origin(req.headers()) {
        return forbidden_origin();
    }
    page_auth(store, req, next, true).await
}

fn strict_same_origin(headers: &HeaderMap) -> bool {
    headers.contains_key(header::ORIGIN) && same_origin(headers)
}

async fn page_auth(store: Store, mut req: Request, next: Next, form: bool) -> Response {
    // A form post is judged as a read: the header a script adds is replaced by
    // the origin check above.
    let method = if form {
        Method::GET
    } else {
        req.method().clone()
    };
    let headers = req.headers().clone();
    let uri = req.uri().clone();
    let guard = Guard::of(req.extensions(), &headers);
    match auth::authenticate(&store, &guard, &method, &headers).await {
        // The pages are the people's UI; a registered agent's key is limited
        // to its projects and cannot be checked page by page.
        Ok((_, _, access)) if !access.is_open() => html_response(
            StatusCode::FORBIDDEN,
            view::message(
                "Not allowed",
                "A registered agent's key cannot be used for the web pages.",
                None,
                None,
            ),
        ),
        Ok((principal, via, _))
            if form && (via != auth::Via::Session || !principal.scope.allows_writes()) =>
        {
            html_response(
                StatusCode::FORBIDDEN,
                view::message(
                    "Not allowed",
                    "This page needs a signed-in session that may change data.",
                    None,
                    None,
                ),
            )
        }
        Ok((principal, via, _)) => {
            let user_id = principal.user_id;
            req.extensions_mut().insert(principal);
            req.extensions_mut().insert(via);
            let card_of = card_project(uri.path());
            let page = async {
                let response = next.run(req).await;
                // An address a page route cannot read, such as a word where a
                // number belongs, is refused in plain text before the page runs.
                if !form && unreadable(&response) {
                    not_found(None)
                } else {
                    response
                }
            };
            in_their_frame(&store, user_id, card_of, page).await
        }
        Err(err)
            if matches!(
                err.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ) =>
        {
            unauthenticated(&store, &headers, &uri).await
        }
        Err(err) => err.into_response(),
    }
}

fn unreadable(response: &Response) -> bool {
    response.status() == StatusCode::BAD_REQUEST
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/plain"))
}

/// Builds a page with the person's look, unread count and inbox count at hand, and draws a
/// "Not found" answer again inside their shell.
async fn in_their_frame(
    store: &Store,
    user_id: i64,
    card_of: Option<String>,
    page: impl Future<Output = Response>,
) -> Response {
    // A look is no reason to refuse a page.
    let chosen = store
        .read(move |c| preferences::appearance(c, user_id))
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "appearance could not be read");
            Default::default()
        });
    let unread = store
        .read(move |c| aurora_store::notifications::unread_count(c, user_id))
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "notifications could not be counted");
            0
        });
    // Pages are for people, who may read every project.
    let waiting = store
        .read(move |c| aurora_store::inbox::count(c, aurora_store::now_millis(), Some(user_id)))
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "the inbox could not be counted");
            0
        });
    let page = async {
        let response = page.await;
        in_their_shell(store, user_id, card_of, response).await
    };
    notifications::with(unread, inbox::with(waiting, theme::with(chosen, page))).await
}

/// Every address no route matches. The API and MCP keep the bare answer; a
/// browser gets the "Not found" page, in the shell when it is signed in.
async fn unknown_address(State(store): State<Store>, req: Request) -> Response {
    let path = req.uri().path();
    let machine = ["/api", "/mcp"].iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    });
    let method = req.method().clone();
    if machine || !(method == Method::GET || method == Method::HEAD) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let headers = req.headers().clone();
    let guard = Guard::of(req.extensions(), &headers);
    match auth::authenticate(&store, &guard, &method, &headers).await {
        Ok((principal, auth::Via::Session, access)) if access.is_open() => {
            in_their_frame(&store, principal.user_id, None, async { not_found(None) }).await
        }
        _ => not_found(None),
    }
}

async fn unauthenticated(store: &Store, headers: &HeaderMap, uri: &Uri) -> Response {
    if headers.contains_key(CSRF_HEADER) {
        // A fetch from the script: a redirect to an HTML form is no use to it.
        return (StatusCode::UNAUTHORIZED, "authentication required").into_response();
    }
    let owner_exists = store.read(store_auth::owner_exists).await.unwrap_or(true);
    if !owner_exists {
        return Redirect::to("/setup").into_response();
    }
    let target = uri.path_and_query().map_or("/", |pq| pq.as_str());
    Redirect::to(&format!("/sign-in?next={}", encode_component(target))).into_response()
}

// ---- sign-in and setup ----

#[derive(Deserialize)]
struct NextQuery {
    next: Option<String>,
}

#[derive(Deserialize)]
struct SignInForm {
    name: String,
    password: String,
    next: Option<String>,
}

#[derive(Deserialize)]
struct SetupForm {
    name: String,
    password: String,
    /// The second typing, which the page always sends.
    confirm: Option<String>,
}

fn signed_in(location: &str, cookie: HeaderValue) -> Response {
    let mut response = Redirect::to(location).into_response();
    let headers = response.headers_mut();
    headers.append(header::SET_COOKIE, cookie);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn sign_in_page(
    State(store): State<Store>,
    guard: Guard,
    headers: HeaderMap,
    Query(query): Query<NextQuery>,
) -> PageResult {
    if !store.read(store_auth::owner_exists).await? {
        return Ok(Redirect::to("/setup").into_response());
    }
    let next = local_path(query.next.as_deref());
    if auth::authenticate(&store, &guard, &Method::GET, &headers)
        .await
        .is_ok()
    {
        return Ok(Redirect::to(next.unwrap_or("/")).into_response());
    }
    Ok(ok(view::sign_in(next, None, "")))
}

async fn sign_in_submit(
    State(store): State<Store>,
    guard: Guard,
    headers: HeaderMap,
    Form(form): Form<SignInForm>,
) -> PageResult {
    if !same_origin(&headers) {
        return Ok(forbidden_origin());
    }
    let next = local_path(form.next.as_deref());
    let typed_name = form.name.clone();
    match auth::open_session_for(&store, &guard, form.name, form.password).await {
        Ok((_, cookie)) => Ok(signed_in(next.unwrap_or("/"), cookie)),
        Err(err) => {
            let mut response = html_response(
                err.status(),
                view::sign_in(next, Some(err.message()), &typed_name),
            );
            if let Some(secs) = err.retry_after() {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(secs));
            }
            Ok(response)
        }
    }
}

async fn setup_page(State(store): State<Store>) -> PageResult {
    if store.read(store_auth::owner_exists).await? {
        return Ok(Redirect::to("/sign-in").into_response());
    }
    Ok(ok(view::setup(None, "")))
}

async fn setup_submit(
    State(store): State<Store>,
    guard: Guard,
    headers: HeaderMap,
    Form(form): Form<SetupForm>,
) -> PageResult {
    if !same_origin(&headers) {
        return Ok(forbidden_origin());
    }
    let SetupForm {
        name,
        password,
        confirm,
    } = form;
    if confirm.is_some_and(|confirm| confirm != password) {
        return Ok(html_response(
            StatusCode::BAD_REQUEST,
            view::setup(Some("The two passwords are not the same."), &name),
        ));
    }
    if let Err(err) = auth::create_owner_account(&store, name.clone(), password.clone()).await {
        return Ok(html_response(
            err.status(),
            view::setup(Some(err.message()), &name),
        ));
    }
    match auth::open_session_for(&store, &guard, name, password).await {
        Ok((_, cookie)) => Ok(signed_in("/", cookie)),
        Err(_) => Ok(Redirect::to("/sign-in").into_response()),
    }
}

// ---- project pages ----

#[derive(Deserialize)]
struct HomeQuery {
    list: Option<String>,
}

async fn home(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HomeQuery>,
) -> PageResult {
    let page = store
        .read(move |c| data::load_home(c, principal.user_id))
        .await?;
    if let ([only], None) = (page.projects.as_slice(), &query.list) {
        return Ok(Redirect::to(&format!("/p/{}", only.key)).into_response());
    }
    Ok(ok(view::home(&page)))
}

/// Pages that show a key once must not be cached or stored.
fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Deserialize)]
struct AgentAddress {
    id: i64,
}

/// The addresses an agent's page and context pages had; its team's window took
/// their place.
async fn agent_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(AgentAddress { id }): Path<AgentAddress>,
) -> PageResult {
    let agent = store
        .read(move |c| aurora_store::agents::get_agent(c, &principal, id))
        .await?;
    let team = format!("/settings/teams?team={}", agent.user_id);
    Ok(Redirect::to(&team).into_response())
}

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    project: Option<String>,
    kind: Option<String>,
    include_archived: Option<String>,
    page: Option<String>,
}

async fn search_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(params): Query<SearchParams>,
) -> PageResult {
    let request = data::SearchRequest {
        q: params.q.unwrap_or_default(),
        project: params.project.filter(|p| !p.is_empty()),
        kind: params.kind,
        include_archived: params
            .include_archived
            .is_some_and(|v| !v.is_empty() && v != "0" && v != "false"),
        page: params
            .page
            .and_then(|p| p.parse::<i64>().ok())
            .map_or(1, |p| p.clamp(1, 10_000)),
    };
    let data = store
        .read(move |c| data::load_search(c, principal.user_id, request))
        .await?;
    let status = match &data.outcome {
        data::SearchOutcome::Refused { status, .. } => *status,
        _ => StatusCode::OK,
    };
    Ok(html_response(status, view::search_page(&data)))
}

async fn load_board(
    store: &Store,
    principal: Principal,
    key: String,
) -> Result<data::BoardData, PageError> {
    Ok(store
        .read(move |c| data::load_board(c, principal.user_id, &key))
        .await?)
}

async fn board_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let board = load_board(&store, principal, key).await?;
    Ok(ok(view::board_page(&board)))
}

async fn board_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let board = load_board(&store, principal, key).await?;
    Ok(ok(view::board_fragment(&board)))
}

async fn load_initiatives(
    store: &Store,
    principal: Principal,
    key: String,
) -> Result<data::InitiativesData, PageError> {
    Ok(store
        .read(move |c| data::load_initiatives(c, &principal, &key))
        .await?)
}

async fn to_initiatives(Path(key): Path<String>) -> Redirect {
    Redirect::to(&format!("/p/{key}/initiatives"))
}

async fn initiatives_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = load_initiatives(&store, principal, key).await?;
    Ok(ok(view::initiatives_page(&data)))
}

async fn initiatives_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = load_initiatives(&store, principal, key).await?;
    Ok(ok(view::initiatives_fragment(&data)))
}

#[derive(Deserialize)]
struct InitiativePageQuery {
    done: Option<String>,
}

async fn initiative_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    Query(query): Query<InitiativePageQuery>,
) -> PageResult {
    let data = store
        .read(move |c| ideas::load_page(c, &principal, &key, id, query.done.as_deref()))
        .await?;
    Ok(no_store(ok(view::initiative_page(&data))))
}

#[derive(Deserialize)]
struct DocumentsQuery {
    parent: Option<i64>,
}

async fn load_documents(
    store: &Store,
    principal: Principal,
    key: String,
    parent: Option<i64>,
) -> Result<data::DocumentsData, PageError> {
    Ok(store
        .read(move |c| data::load_documents(c, principal.user_id, &key, parent))
        .await?)
}

async fn documents_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<DocumentsQuery>,
) -> PageResult {
    let data = load_documents(&store, principal, key, query.parent).await?;
    Ok(ok(view::documents_page(&data)))
}

async fn documents_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = load_documents(&store, principal, key, None).await?;
    Ok(ok(view::documents_fragment(&data)))
}

async fn load_document(
    store: &Store,
    principal: Principal,
    key: String,
    id: i64,
) -> Result<data::DocumentData, PageError> {
    Ok(store
        .read(move |c| data::load_document(c, principal.user_id, &key, id))
        .await?)
}

async fn document_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = load_document(&store, principal, key, id).await?;
    Ok(ok(view::document_page(&data)))
}

async fn document_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = load_document(&store, principal, key, id).await?;
    Ok(ok(view::document_fragment(&data)))
}

async fn history_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = store
        .read(move |c| data::load_history(c, principal.user_id, &key, id))
        .await?;
    Ok(ok(view::history_page(&data)))
}

async fn revision_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id, number)): Path<(String, i64, i64)>,
    headers: HeaderMap,
) -> PageResult {
    let data = store
        .read(move |c| data::load_revision(c, principal.user_id, &key, id, number))
        .await?;
    Ok(ok(if project_settings::scripted(&headers) {
        document_history::revision_part(&data)
    } else {
        document_history::revision_page(&data)
    }))
}

#[derive(Deserialize)]
struct IssueQuery {
    /// What became of a workflow link the person just decided.
    link: Option<String>,
}

async fn issue_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    headers: HeaderMap,
    Query(query): Query<IssueQuery>,
) -> PageResult {
    let window = project_settings::scripted(&headers);
    let url = store.public_url();
    let (mut issue, agents, chats, plan) = store
        .read(move |c| {
            let mut issue = data::load_issue(c, principal.user_id, &key, number)?;
            let people = issue.teams.people(issue.detail.issue.assignee_id).is_some();
            if people {
                issue.brief = Some(aurora_store::prompt::brief::brief(
                    c,
                    aurora_store::now_millis(),
                    &key,
                    number,
                    url.as_deref(),
                )?);
            }
            // Who a run can be started with, from the window.
            let mut agents = Vec::new();
            let mut chats = None;
            let mut plan = None;
            if window {
                let idea = issue.columns.iter().any(|column| {
                    column.id == issue.detail.issue.column_id
                        && column.state_type == StateType::Idea
                });
                if idea || !issue.detail.children.is_empty() {
                    plan = Some(plans_view::CardPlan {
                        tasks: aurora_store::plans::tree(
                            c,
                            aurora_store::now_millis(),
                            principal.user_id,
                            &key,
                            number,
                        )?,
                        check: aurora_store::plans::check(c, &key, number)?,
                    });
                }
                agents = aurora_store::agents::list_agents(c, &principal)?;
                agents.retain(|agent| agent.enabled && agent.projects.contains(&key));
                // A chat only answers, so any team can be asked.
                if issue.user.kind == "human" {
                    chats = Some(chats_view::CardChats {
                        chats: aurora_store::card_chats::list(c, principal.user_id, &key, number)?,
                        teams: agents.clone(),
                        planner: if idea {
                            aurora_store::card_chats::planning::planner(c, &key)?
                        } else {
                            None
                        },
                    });
                }
                // On a card a human team holds, only a role team may act.
                if people {
                    agents.retain(|agent| {
                        issue
                            .teams
                            .get(agent.user_id)
                            .is_some_and(|team| team.duty == aurora_store::teams::Duty::Role)
                    });
                }
            }
            Ok((issue, agents, chats, plan))
        })
        .await?;
    issue.link_answer = query.link;
    Ok(ok(if window {
        view::issue_window(&issue, &agents, chats.as_ref(), plan.as_ref())
    } else {
        view::issue_page(&issue)
    }))
}

#[derive(Deserialize, Default)]
struct ArtifactsQuery {
    artifact: Option<i64>,
    revision: Option<i64>,
    size: Option<String>,
    /// `compare` or `icons`, for a picture that offers it.
    view: Option<String>,
    /// The two revisions compared.
    from: Option<i64>,
    to: Option<i64>,
}

/// The card's page with `tab` selected, holding `panel`.
async fn card_with_tab(
    store: &Store,
    user_id: i64,
    key: String,
    number: i64,
    tab: view::CardTab,
    panel: maud::Markup,
    status: StatusCode,
) -> PageResult {
    let data = store
        .read(move |c| data::load_issue(c, user_id, &key, number))
        .await?;
    Ok(html_response(status, view::card_page(&data, tab, panel)))
}

/// The script gets what the tab holds; a browser gets the card's page.
async fn artifacts_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    headers: HeaderMap,
    Query(query): Query<ArtifactsQuery>,
) -> PageResult {
    if project_settings::scripted(&headers) {
        let data = artifacts_data(&store, principal, key, number, query).await?;
        return Ok(ok(artifacts_view::part(&data)));
    }
    artifacts_response(&store, principal, key, number, query, None).await
}

/// The Artifacts tab, with `notice` (status, text) when the last press did
/// nothing.
async fn artifacts_response(
    store: &Store,
    principal: Principal,
    key: String,
    number: i64,
    query: ArtifactsQuery,
    notice: Option<(StatusCode, String)>,
) -> PageResult {
    let mut data = artifacts_data(store, principal, key.clone(), number, query).await?;
    let mut status = StatusCode::OK;
    if let Some((refused, text)) = notice {
        data.notice = Some(text);
        status = refused;
    }
    card_with_tab(
        store,
        principal.user_id,
        key,
        number,
        view::CardTab::Artifacts,
        artifacts_view::part(&data),
        status,
    )
    .await
}

async fn artifacts_data(
    store: &Store,
    principal: Principal,
    key: String,
    number: i64,
    query: ArtifactsQuery,
) -> Result<data::ArtifactsData, PageError> {
    let db = store.path().to_path_buf();
    let (mut data, folder) = store
        .read(move |c| {
            let data = data::load_artifacts(
                c,
                principal.scope.allows_writes(),
                &key,
                number,
                query.artifact,
                query.revision,
            )?;
            Ok(((data, query), aurora_store::artifacts::folder(c, &db)?))
        })
        .await
        .map(|((data, query), folder)| {
            let mut data = data;
            data.actual_size = query.size.as_deref() == Some("actual");
            data.view = artifact_images::ImageView::from_query(query.view.as_deref());
            data.compare = (query.from, query.to);
            (data, folder)
        })?;
    let shown = data
        .selected
        .as_ref()
        .and_then(|a| a.revisions.iter().find(|r| r.number == data.shown));
    let wanted = shown
        .filter(|r| r.media_type.starts_with("text/") && r.has_file())
        .and_then(|r| r.sha256.clone());
    let picture = shown
        .filter(|r| artifact_images::is_picture(r))
        .and_then(|r| r.sha256.clone());
    if let Some(sha256) = wanted {
        data.text = Some(read_text(folder, sha256).await);
    } else if let Some(sha256) = picture {
        // An unreadable file only means the icon viewer is not offered.
        data.square = read_start(folder, sha256, IMAGE_HEADER_BYTES)
            .await
            .ok()
            .and_then(|bytes| image_size::dimensions(&bytes))
            .is_some_and(|(width, height)| width == height);
    }
    Ok(data)
}

#[derive(Deserialize)]
struct ArtifactDecideForm {
    request_id: String,
    artifact: i64,
    /// The revision the page showed; a decision never lands on a newer one.
    revision: i64,
    decision: String,
    reason: Option<String>,
}

fn artifact_back(key: &str, number: i64, artifact: i64, revision: i64) -> String {
    format!("/p/{key}/{number}/artifacts?artifact={artifact}&revision={revision}#artifact-review")
}

/// Approve or reject from the Artifacts tab: a plain form post carrying the
/// request id the page was drawn with, so pressing twice records one decision.
async fn artifact_decide_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<ArtifactDecideForm>,
) -> PageResult {
    use aurora_store::artifact_review::{self, Verdict};
    let shown = ArtifactsQuery {
        artifact: Some(form.artifact),
        revision: Some(form.revision),
        ..ArtifactsQuery::default()
    };
    let verdict = match form.decision.as_str() {
        "approve" => Verdict::Approve,
        "reject" => Verdict::Reject,
        _ => {
            let text = "Choose approve or reject.".to_string();
            return artifacts_response(
                &store,
                principal,
                key,
                number,
                shown,
                Some((StatusCode::UNPROCESSABLE_ENTITY, text)),
            )
            .await;
        }
    };
    let reason = form.reason.unwrap_or_default();
    let (k, text, by) = (key.clone(), reason.clone(), principal);
    let (artifact, revision) = (form.artifact, form.revision);
    let applied = contexts::apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[
            b"page-artifact-decide",
            key.as_bytes(),
            artifact.to_string().as_bytes(),
            revision.to_string().as_bytes(),
            verdict.as_str().as_bytes(),
            reason.as_bytes(),
        ],
        move |tx| {
            artifact_review::decide(
                tx,
                aurora_store::now_millis(),
                &by,
                &k,
                artifact,
                revision,
                verdict,
                Some(&text),
            )
            .map(|_| ())
        },
    )
    .await;
    match applied {
        Ok(()) => {
            Ok(Redirect::to(&artifact_back(&key, number, artifact, revision)).into_response())
        }
        Err(err) => {
            let notice = (err.status(), format!("Not recorded: {}", err.message()));
            artifacts_response(&store, principal, key, number, shown, Some(notice)).await
        }
    }
}

#[derive(Deserialize)]
struct ArtifactCommentForm {
    request_id: String,
    artifact: i64,
    revision: i64,
    body: String,
}

/// A comment on one revision from the Artifacts tab, once per request id.
async fn artifact_comment_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<ArtifactCommentForm>,
) -> PageResult {
    let shown = ArtifactsQuery {
        artifact: Some(form.artifact),
        revision: Some(form.revision),
        ..ArtifactsQuery::default()
    };
    let (k, text, by) = (key.clone(), form.body.clone(), principal);
    let (artifact, revision) = (form.artifact, form.revision);
    let applied = contexts::apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[
            b"page-artifact-comment",
            key.as_bytes(),
            artifact.to_string().as_bytes(),
            revision.to_string().as_bytes(),
            form.body.as_bytes(),
        ],
        move |tx| {
            aurora_store::artifact_review::add_comment(
                tx,
                aurora_store::now_millis(),
                &by,
                &k,
                artifact,
                revision,
                &text,
            )
            .map(|_| ())
        },
    )
    .await;
    match applied {
        Ok(()) => {
            Ok(Redirect::to(&artifact_back(&key, number, artifact, revision)).into_response())
        }
        Err(err) => {
            let notice = (err.status(), format!("Not saved: {}", err.message()));
            artifacts_response(&store, principal, key, number, shown, Some(notice)).await
        }
    }
}

/// How far into a picture its dimensions are looked for; metadata may come
/// before them.
const IMAGE_HEADER_BYTES: u64 = 1024 * 1024;

/// The first `limit` bytes of a stored file.
async fn read_start(
    folder: std::path::PathBuf,
    sha256: String,
    limit: u64,
) -> Result<Vec<u8>, String> {
    use std::io::Read;
    tokio::task::spawn_blocking(move || {
        let path =
            aurora_store::artifacts::file_path(&folder, &sha256).map_err(|e| e.to_string())?;
        let file = std::fs::File::open(path)
            .map_err(|_| "The file is missing from the artifact folder.".to_string())?;
        let mut bytes = Vec::new();
        file.take(limit)
            .read_to_end(&mut bytes)
            .map_err(|_| "The file could not be read.".to_string())?;
        Ok::<_, String>(bytes)
    })
    .await
    .map_err(|_| "The file could not be read.".to_string())?
}

/// The start of a stored text file, and whether more follows.
async fn read_text(folder: std::path::PathBuf, sha256: String) -> Result<(String, bool), String> {
    let read = read_start(folder, sha256, data::TEXT_VIEW_BYTES as u64 + 1).await?;
    let cut = read.len() > data::TEXT_VIEW_BYTES;
    let shown = &read[..read.len().min(data::TEXT_VIEW_BYTES)];
    Ok((String::from_utf8_lossy(shown).into_owned(), cut))
}

#[derive(Deserialize, Default)]
struct ChangesQuery {
    from: Option<String>,
    to: Option<String>,
    /// The line whose comment box to open: file, side and line number.
    path: Option<String>,
    side: Option<String>,
    line: Option<i64>,
    /// The diff layout to show and remember: `unified` or `split`.
    layout: Option<String>,
}

/// Remembers the reader's diff layout in this browser; nothing secret, and
/// no script reads it.
const DIFF_LAYOUT_COOKIE: &str = "aurora_diff_layout";

async fn changes_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    headers: HeaderMap,
    Query(mut query): Query<ChangesQuery>,
) -> PageResult {
    use diff_view::Layout;
    let asked = query.layout.as_deref().and_then(Layout::parse);
    let layout = asked
        .or_else(|| theme::cookie_value(&headers, DIFF_LAYOUT_COOKIE).and_then(Layout::parse))
        .unwrap_or_default();
    query.layout = Some(layout.as_str().to_string());
    let mut response = if project_settings::scripted(&headers) {
        let (data, diff) = changes_data(&store, principal, key, number, query).await?;
        ok(changes_view::part(&data, diff.as_ref()))
    } else {
        changes_response(&store, principal, key, number, query, None).await?
    };
    if let Some(asked) = asked {
        let cookie = format!(
            "{DIFF_LAYOUT_COOKIE}={}; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly",
            asked.as_str()
        );
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    Ok(response)
}

/// Follows each open line thread of an earlier revision into the newest one
/// through the diff between the two (cached per pair).
async fn follow_earlier(data: &mut data::ChangesData, loaded: &crate::gitwork::diff::Loaded) {
    use crate::gitwork::carry::{Outdated, Placement, carry};
    let Some(change) = data.change.as_ref() else {
        return;
    };
    let Some(newest) = change.revisions.last() else {
        return;
    };
    let base_of = |revision: &str| {
        change
            .revisions
            .iter()
            .find(|r| r.revision == revision)
            .and_then(|r| r.base.clone())
    };
    for earlier in &mut data.earlier {
        let Some(anchor) = earlier.thread.anchor.as_ref() else {
            continue;
        };
        let same_base =
            base_of(&earlier.revision).is_some_and(|b| newest.base.as_ref() == Some(&b));
        let placement = match loaded
            .between(Some(&earlier.revision), Some(&newest.revision))
            .await
        {
            Ok(diff) => carry(&diff, anchor, same_base),
            Err(_) => Placement::Outdated {
                why: Outdated::NoDiff,
            },
        };
        earlier.placement = Some(placement);
    }
}

/// Why the last press of a button on the Changes tab did nothing, shown by
/// the part it belongs to.
enum Notice {
    Integration(String),
    Review(String),
    Comment(String),
}

/// The Changes tab, with `notice` (status, text) by the button whose last
/// press did nothing.
async fn changes_response(
    store: &Store,
    principal: Principal,
    key: String,
    number: i64,
    query: ChangesQuery,
    notice: Option<(StatusCode, Notice)>,
) -> PageResult {
    let (mut data, diff) = changes_data(store, principal, key.clone(), number, query).await?;
    let status = notice
        .as_ref()
        .map_or(StatusCode::OK, |(status, _)| *status);
    match notice {
        Some((_, Notice::Integration(text))) => data.notice = Some(text),
        Some((_, Notice::Review(text))) => data.review_notice = Some(text),
        Some((_, Notice::Comment(text))) => data.comment_notice = Some(text),
        None => {}
    }
    card_with_tab(
        store,
        principal.user_id,
        key,
        number,
        view::CardTab::Changes,
        changes_view::part(&data, diff.as_ref()),
        status,
    )
    .await
}

type CardDiff = Option<Result<crate::gitwork::diff::ChangeDiff, crate::gitwork::diff::DiffError>>;

async fn changes_data(
    store: &Store,
    principal: Principal,
    key: String,
    number: i64,
    query: ChangesQuery,
) -> Result<(data::ChangesData, CardDiff), PageError> {
    let mut data = store
        .read(move |c| data::load_changes(c, &principal, &key, number))
        .await?;
    data.layout = query
        .layout
        .as_deref()
        .and_then(diff_view::Layout::parse)
        .unwrap_or_default();
    data.compose = match (query.path, query.side.as_deref(), query.line) {
        (Some(path), Some(side), Some(line)) if line > 0 => {
            aurora_store::review_comments::Side::parse(side)
                .map(|side| aurora_store::review_comments::Anchor { path, side, line })
        }
        _ => None,
    };
    let active = data.change.as_ref().is_some_and(|c| c.state.is_active());
    if data.integration_allowed
        && active
        && let (Some(repo), Some(target)) = (&data.project.repo_path, &data.target)
    {
        data.checked_out = crate::gitwork::integrate::checked_out_warning(
            &crate::gitwork::Git::system(),
            repo,
            Some(target),
        )
        .await;
    }
    let has_revisions = data
        .change
        .as_ref()
        .is_some_and(|c| !c.revisions.is_empty());
    let diff = if has_revisions {
        let loaded = crate::gitwork::diff::Loaded {
            change: data.change.clone(),
            repo: data.project.repo_path.clone(),
        };
        follow_earlier(&mut data, &loaded).await;
        Some(
            loaded
                .between(query.from.as_deref(), query.to.as_deref())
                .await,
        )
    } else {
        None
    };
    Ok((data, diff))
}

#[derive(Deserialize)]
struct IntegrateForm {
    request_id: String,
}

/// The Integrate button: a plain form post with the request id the page was
/// drawn with, so pressing it twice integrates once. Back to the tab when
/// the attempt was recorded (integrated, conflict); the tab with the reason
/// otherwise.
async fn integrate_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<IntegrateForm>,
) -> PageResult {
    let plain = ChangesQuery::default;
    let request = match aurora_store::request_log::RequestKey::new(
        principal.user_id,
        &form.request_id,
        &[
            b"page-integrate",
            key.as_bytes(),
            number.to_string().as_bytes(),
        ],
    ) {
        Ok(request) => request,
        Err(why) => {
            let err = crate::routes::ApiError::from(StoreError::from(why));
            let notice = (err.status(), Notice::Integration(err.message().to_string()));
            return changes_response(&store, principal, key, number, plain(), Some(notice)).await;
        }
    };
    let run = crate::gitwork::integrate::integrate_logged(
        &store,
        &crate::gitwork::Git::system(),
        principal,
        &key,
        number,
        request,
        crate::routes::integration_reply,
    )
    .await;
    let (status, body) = match run {
        Ok(aurora_store::request_log::Run::Fresh(reply)) => (reply.status, Some(reply.body)),
        Ok(aurora_store::request_log::Run::Replayed(replayed)) => (replayed.status, replayed.body),
        Err(StoreError::Rejected(Rejection::NotFound(_))) => return Err(PageError::NotFound),
        Err(err) => {
            let err = crate::routes::ApiError::from(err);
            let notice = (err.status(), Notice::Integration(err.message().to_string()));
            return changes_response(&store, principal, key, number, plain(), Some(notice)).await;
        }
    };
    if status == 200 {
        return Ok(Redirect::to(&format!("/p/{key}/{number}/changes")).into_response());
    }
    let why = body
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|value| value["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| "The change was not integrated.".to_string());
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::CONFLICT);
    changes_response(
        &store,
        principal,
        key,
        number,
        plain(),
        Some((
            status,
            Notice::Integration(format!("Not integrated: {why}")),
        )),
    )
    .await
}

#[derive(Deserialize)]
struct OverrideForm {
    request_id: String,
    /// The revision the page showed; an override never lands on a newer one.
    revision: String,
    reason: Option<String>,
    /// `validation` for the validation gate, `paths` for the path limit; the
    /// review gate otherwise.
    gate: Option<String>,
}

/// The owner's confirmed override of the review or validation gate, from the Changes tab.
/// It only lifts the block; integrating stays its own press.
async fn override_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<OverrideForm>,
) -> PageResult {
    let revision = form.revision.trim().to_string();
    let reason = filled(form.reason.as_deref())
        .unwrap_or("No reason given.")
        .to_string();
    let by = principal;
    let (k, rev, why) = (key.clone(), revision.clone(), reason.clone());
    let gate = form.gate.unwrap_or_default();
    let what: &[u8] = match gate.as_str() {
        "validation" => b"page-validation-override",
        "paths" => b"page-paths-override",
        _ => b"page-override",
    };
    let applied = contexts::apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[
            what,
            key.as_bytes(),
            number.to_string().as_bytes(),
            revision.as_bytes(),
            reason.as_bytes(),
        ],
        move |tx| {
            let newest = aurora_store::changes::for_issue(tx, &k, number)?
                .and_then(|c| c.revisions.last().map(|r| r.revision.clone()));
            if newest.as_deref().is_some_and(|newest| newest != rev) {
                return Err(Rejection::Conflict(
                    "a newer revision arrived after this page was drawn; read its diff first"
                        .into(),
                )
                .into());
            }
            let now = aurora_store::now_millis();
            match gate.as_str() {
                "validation" => {
                    aurora_store::validation_gate::override_validation(
                        tx, now, &by, &k, number, &why,
                    )?;
                }
                "paths" => {
                    aurora_store::write_limit::override_paths(tx, now, &by, &k, number, &why)?;
                }
                _ => {
                    aurora_store::review_gate::override_review(tx, now, &by, &k, number, &why)?;
                }
            }
            Ok(())
        },
    )
    .await;
    match applied {
        Ok(()) => Ok(
            Redirect::to(&format!("/p/{key}/{number}/changes#change-integration")).into_response(),
        ),
        Err(err) => {
            let notice = (
                err.status(),
                Notice::Integration(format!("Not overridden: {}", err.message())),
            );
            changes_response(
                &store,
                principal,
                key,
                number,
                ChangesQuery::default(),
                Some(notice),
            )
            .await
        }
    }
}

#[derive(Deserialize)]
struct DecideForm {
    request_id: String,
    /// The revision the page showed; a decision never lands on a newer one.
    revision: String,
    decision: String,
    note: Option<String>,
}

/// A decision from the review panel: a plain form post with the request id
/// the page was drawn with, so pressing twice records one decision. Opens
/// the newest revision's review first when it has none, in the same
/// transaction; the store's rules decide who may. Back to the tab, or the
/// tab with the reason by the buttons.
async fn decide_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<DecideForm>,
) -> PageResult {
    use aurora_store::reviews::{self, Verdict};
    let Some(verdict) = Verdict::parse(&form.decision) else {
        let notice = Notice::Review("Choose approve, request changes or reject.".into());
        return changes_response(
            &store,
            principal,
            key,
            number,
            ChangesQuery::default(),
            Some((StatusCode::UNPROCESSABLE_ENTITY, notice)),
        )
        .await;
    };
    let note = form.note.unwrap_or_default();
    let revision = form.revision.trim().to_string();
    let by = principal;
    let (k, rev, text) = (key.clone(), revision.clone(), note.clone());
    let applied = contexts::apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[
            b"page-decide",
            key.as_bytes(),
            number.to_string().as_bytes(),
            revision.as_bytes(),
            verdict.as_str().as_bytes(),
            note.as_bytes(),
        ],
        move |tx| {
            let now = aurora_store::now_millis();
            let newest = aurora_store::changes::for_issue(tx, &k, number)?
                .and_then(|c| c.revisions.last().map(|r| r.revision.clone()));
            if newest.as_deref().is_some_and(|newest| newest != rev) {
                return Err(Rejection::Conflict(
                    "a newer revision arrived after this page was drawn; \
                     read its diff, then decide on it"
                        .into(),
                )
                .into());
            }
            let review = reviews::open(tx, now, &by, &k, number, Some(&rev))?;
            reviews::decide(tx, now, &by, &k, number, review.id, verdict, Some(&text))?;
            Ok(())
        },
    )
    .await;
    match applied {
        Ok(()) => {
            Ok(Redirect::to(&format!("/p/{key}/{number}/changes#change-review")).into_response())
        }
        // A missing task or project answers the tab's own not-found page.
        Err(err) => {
            let notice = (
                err.status(),
                Notice::Review(format!("Not recorded: {}", err.message())),
            );
            changes_response(
                &store,
                principal,
                key,
                number,
                ChangesQuery::default(),
                Some(notice),
            )
            .await
        }
    }
}

#[derive(Deserialize)]
struct ReworkForm {
    request_id: String,
    /// The revision the page showed; the offer was about that one.
    revision: String,
}

/// Starts the agent that made the newest revision, after its review asked for
/// changes: a manual start whose first message carries the review. A repeat of
/// the same press starts nothing more.
async fn rework_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<crate::Runner>>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<ReworkForm>,
) -> PageResult {
    let refused = |status, why: &str| {
        let notice = Notice::Review(format!("Not started: {why}"));
        changes_response(
            &store,
            principal,
            key.clone(),
            number,
            ChangesQuery::default(),
            Some((status, notice)),
        )
    };
    let Some(runner) = runner else {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "the runner is not running on this server",
        )
        .await;
    };
    let revision = form.revision.trim().to_string();
    let started = std::sync::Arc::new(std::sync::Mutex::new(None));
    let slot = started.clone();
    let (creator, k, rev, by) = (runner.clone(), key.clone(), revision.clone(), principal);
    let applied = contexts::apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[
            b"page-rework",
            key.as_bytes(),
            number.to_string().as_bytes(),
            revision.as_bytes(),
        ],
        move |tx| {
            let newest = aurora_store::changes::for_issue(tx, &k, number)?
                .and_then(|c| c.revisions.last().map(|r| r.revision.clone()));
            let offer = aurora_store::review_notes::rework(tx, &by, &k, number)?;
            let (Some(offer), true) = (offer, newest.as_deref() == Some(rev.as_str())) else {
                return Err(Rejection::Conflict(
                    "there is nothing to start: the change or its review moved on, the card \
                     already has a run, or the agent can no longer work here"
                        .into(),
                )
                .into());
            };
            let request = crate::runner::StartRequest {
                agent_id: offer.agent_id,
                project: k,
                number,
                reason: aurora_store::runs::RunReason::Manual,
                trigger_event_id: None,
                comment_id: None,
                actor: Some(by.user_id),
                message: None,
                base_branch: None,
                context_id: None,
                context_name: None,
                fresh: false,
            };
            let created = creator.create_in_tx(tx, aurora_store::now_millis(), &request)?;
            *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(created);
            Ok(())
        },
    )
    .await;
    if let Err(err) = applied {
        return refused(err.status(), err.message()).await;
    }
    let created = started
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(created) = created {
        runner.wake();
        runner.launch(created);
    }
    Ok(Redirect::to(&format!("/p/{key}/{number}/changes#change-review")).into_response())
}

#[derive(Deserialize)]
struct CommentForm {
    request_id: String,
    /// The revision the page showed; a comment never lands on a newer one.
    revision: String,
    body: String,
    parent: Option<String>,
    path: Option<String>,
    side: Option<String>,
    line: Option<String>,
}

fn filled(field: Option<&str>) -> Option<&str> {
    field.map(str::trim).filter(|f| !f.is_empty())
}

/// Shows the Changes tab with why a comment was not saved.
async fn comment_refused(
    store: &Store,
    principal: Principal,
    key: String,
    number: i64,
    status: StatusCode,
    why: &str,
) -> PageResult {
    let notice = (status, Notice::Comment(format!("Not saved: {why}")));
    changes_response(
        store,
        principal,
        key,
        number,
        ChangesQuery::default(),
        Some(notice),
    )
    .await
}

/// A comment, a line comment or a reply from the Changes tab: a plain form
/// post with the request id the page was drawn with, so pressing twice adds
/// one comment. Opens the newest revision's review first when it has none,
/// in the same transaction; the store's rules decide who may.
async fn comment_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<CommentForm>,
) -> PageResult {
    use aurora_store::review_comments::{self, NewReviewComment, Side};
    let parent = match filled(form.parent.as_deref()).map(str::parse::<i64>) {
        None => None,
        Some(Ok(id)) => Some(id),
        Some(Err(_)) => {
            let why = "the comment to reply to is not a number";
            return comment_refused(
                &store,
                principal,
                key,
                number,
                StatusCode::UNPROCESSABLE_ENTITY,
                why,
            )
            .await;
        }
    };
    let side = filled(form.side.as_deref()).map(Side::parse);
    let line = filled(form.line.as_deref()).map(str::parse::<i64>);
    let (side, line) = match (side, line) {
        (Some(None), _) | (_, Some(Err(_))) => {
            let why = "a line comment names the side (old or new) and the line number";
            return comment_refused(
                &store,
                principal,
                key,
                number,
                StatusCode::UNPROCESSABLE_ENTITY,
                why,
            )
            .await;
        }
        (side, line) => (side.flatten(), line.and_then(Result::ok)),
    };
    let path = filled(form.path.as_deref()).map(str::to_string);
    let back = match (parent, &path, side, line) {
        (Some(parent), ..) => format!("rt-{parent}"),
        (None, Some(path), Some(side), Some(line)) => {
            let side = match side {
                Side::Old => diff_view::Side::Old,
                Side::New => diff_view::Side::New,
            };
            diff_view::line_anchor(path, side, u64::try_from(line).unwrap_or(0))
        }
        _ => "change-comments".to_string(),
    };
    let revision = form.revision.trim().to_string();
    let new = NewReviewComment {
        body: form.body.clone(),
        parent,
        path,
        side,
        line,
    };
    let fingerprint = format!("{parent:?}|{:?}|{side:?}|{line:?}", new.path);
    let by = principal;
    let k = key.clone();
    let rev = revision.clone();
    let applied = contexts::apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[
            b"page-review-comment",
            key.as_bytes(),
            number.to_string().as_bytes(),
            revision.as_bytes(),
            fingerprint.as_bytes(),
            form.body.as_bytes(),
        ],
        move |tx| {
            let now = aurora_store::now_millis();
            let newest = aurora_store::changes::for_issue(tx, &k, number)?
                .and_then(|c| c.revisions.last().map(|r| (r.id, r.revision.clone())));
            let Some((revision_id, newest)) = newest else {
                return Err(Rejection::NotFound("revision".into()).into());
            };
            if newest != rev {
                return Err(Rejection::Conflict(
                    "a newer revision arrived after this page was drawn; \
                     read its diff, then comment on it"
                        .into(),
                )
                .into());
            }
            let existing = aurora_store::reviews::for_issue(tx, &k, number)?
                .into_iter()
                .find(|r| r.revision_id == revision_id)
                .map(|r| r.id);
            let review = match existing {
                Some(id) => id,
                None => aurora_store::reviews::open(tx, now, &by, &k, number, Some(&rev))?.id,
            };
            review_comments::add(tx, now, &by, &k, number, review, new)?;
            Ok(())
        },
    )
    .await;
    match applied {
        Ok(()) => Ok(Redirect::to(&format!("/p/{key}/{number}/changes#{back}")).into_response()),
        Err(err) => {
            comment_refused(&store, principal, key, number, err.status(), err.message()).await
        }
    }
}

#[derive(Deserialize)]
struct ThreadForm {
    request_id: String,
    review: i64,
    /// `edit`, `resolve` or `reopen`.
    action: String,
    body: Option<String>,
}

/// Edit a comment, or resolve or reopen its thread, from the Changes tab: a
/// plain form post, safe to repeat; the store's rules decide who may.
async fn thread_submit(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, comment)): Path<(String, i64, i64)>,
    Form(form): Form<ThreadForm>,
) -> PageResult {
    use aurora_store::review_comments;
    let action = form.action.clone();
    let act = action.clone();
    if !matches!(action.as_str(), "edit" | "resolve" | "reopen") {
        let why = "choose edit, resolve or reopen";
        return comment_refused(
            &store,
            principal,
            key,
            number,
            StatusCode::UNPROCESSABLE_ENTITY,
            why,
        )
        .await;
    }
    let body = form.body.unwrap_or_default();
    let by = principal;
    let k = key.clone();
    let (review, text) = (form.review, body.clone());
    let applied = contexts::apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[
            b"page-review-thread",
            key.as_bytes(),
            number.to_string().as_bytes(),
            review.to_string().as_bytes(),
            comment.to_string().as_bytes(),
            action.as_bytes(),
            body.as_bytes(),
        ],
        move |tx| {
            let now = aurora_store::now_millis();
            match act.as_str() {
                "edit" => {
                    review_comments::edit(tx, now, &by, &k, number, review, comment, &text)?;
                }
                other => {
                    let resolved = other == "resolve";
                    review_comments::set_resolved(
                        tx, now, &by, &k, number, review, comment, resolved,
                    )?;
                }
            }
            Ok(())
        },
    )
    .await;
    match applied {
        Ok(()) => {
            Ok(Redirect::to(&format!("/p/{key}/{number}/changes#rc-{comment}")).into_response())
        }
        Err(err) => {
            comment_refused(&store, principal, key, number, err.status(), err.message()).await
        }
    }
}

async fn runs_fragment(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> PageResult {
    let data = store
        .read(move |c| data::load_issue_runs(c, &key, number))
        .await?;
    Ok(ok(view::runs_fragment(&data)))
}

async fn load_dashboard(
    store: &Store,
    principal: Principal,
) -> Result<data::DashboardData, PageError> {
    Ok(store
        .read(move |c| data::load_dashboard(c, principal.user_id))
        .await?)
}

async fn dashboard_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> PageResult {
    let data = load_dashboard(&store, principal).await?;
    Ok(no_store(ok(dashboard_view::dashboard_page(&data))))
}

async fn dashboard_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> PageResult {
    let data = load_dashboard(&store, principal).await?;
    Ok(no_store(ok(dashboard_view::dashboard_fragment(
        &data.dashboard,
        &data.plans,
    ))))
}

/// The filters live in the address. An empty or unreadable value filters
/// nothing; a project that does not exist matches nothing.
#[derive(Deserialize)]
struct RunListParams {
    status: Option<String>,
    agent: Option<String>,
    project: Option<String>,
    page: Option<String>,
}

async fn load_run_list(
    store: &Store,
    principal: Principal,
    params: RunListParams,
) -> Result<data::RunListData, PageError> {
    let filter = aurora_store::run_list::Filter {
        status: params
            .status
            .as_deref()
            .and_then(aurora_store::runs::RunStatus::parse),
        agent_id: params.agent.and_then(|a| a.parse().ok()),
        project: params.project.filter(|p| !p.is_empty()),
    };
    let page = params
        .page
        .and_then(|p| p.parse::<i64>().ok())
        .map_or(1, |p| p.clamp(1, 10_000));
    Ok(store
        .read(move |c| data::load_run_list(c, principal.user_id, filter, page))
        .await?)
}

async fn run_list_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(params): Query<RunListParams>,
) -> PageResult {
    let data = load_run_list(&store, principal, params).await?;
    Ok(no_store(ok(runs_view::page(&data))))
}

async fn run_list_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(params): Query<RunListParams>,
) -> PageResult {
    let data = load_run_list(&store, principal, params).await?;
    Ok(no_store(ok(runs_view::fragment(&data))))
}

async fn load_run(
    store: &Store,
    principal: Principal,
    key: String,
    id: i64,
) -> Result<data::RunPageData, PageError> {
    Ok(store
        .read(move |c| data::load_run(c, &principal, &key, id))
        .await?)
}

async fn run_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    headers: HeaderMap,
) -> PageResult {
    let data = load_run(&store, principal, key, id).await?;
    Ok(no_store(ok(if project_settings::scripted(&headers) {
        view::run_part(&data)
    } else {
        view::run_page(&data)
    })))
}

async fn run_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = load_run(&store, principal, key, id).await?;
    Ok(no_store(ok(view::run_fragment(&data))))
}

async fn activity_fragment(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> PageResult {
    let activity = store
        .read(move |c| data::load_activity(c, &key, number))
        .await?;
    Ok(ok(view::activity_fragment(&activity)))
}

async fn chat_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, chat)): Path<(String, i64, i64)>,
) -> PageResult {
    let detail = store
        .read(move |c| {
            let detail = aurora_store::card_chats::detail(c, principal.user_id, chat)?;
            if detail.chat.project != key || detail.chat.number != number {
                return Err(aurora_store::Rejection::NotFound("chat".into()).into());
            }
            Ok(detail)
        })
        .await?;
    Ok(no_store(ok(chats_view::part(&detail))))
}

async fn comments_fragment(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
) -> PageResult {
    let data = store
        .read(move |c| data::load_comments(c, principal.user_id, &key, number))
        .await?;
    Ok(ok(view::comments_fragment(&data)))
}
