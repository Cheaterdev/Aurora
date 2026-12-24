//! Extensions over HTTP: registration and lifecycle (owner), the extension's
//! own endpoints (`/extensions/self...`), and the permission gate that limits
//! what an extension's key may call on REST and MCP.
//!
//! The gate is a table from (method, path) to the permission that covers it.
//! A route not in the table is refused, so a route added later is unavailable
//! to extensions until someone decides which permission covers it. The rules
//! and the catalogue are in `docs/extensions.md`.

use std::sync::Arc;

use aurora_store::auth::Principal;
use aurora_store::events::Start;
use aurora_store::extensions::{self, Grant, Manifest};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;

use crate::auth::{Access, no_store};
use crate::idem;
use crate::routes::{ApiError, ApiJson, ApiQuery, ApiResult};

// ---- the gate ----

/// What the gate says about one request.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Open to every extension (its own manifest, who it is).
    Open,
    Needs(&'static str),
    /// Not available to extensions at all.
    Refused,
}

fn forbidden(message: String) -> ApiError {
    StoreError::from(Rejection::Forbidden(message)).into()
}

/// What covers a REST request. `path` may carry the `/api/v1` prefix.
pub(crate) fn rest_verdict(method: &Method, path: &str) -> Verdict {
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let get = *method == Method::GET || *method == Method::HEAD;
    let post = *method == Method::POST;
    let patch = *method == Method::PATCH;
    let delete = *method == Method::DELETE;
    match segments.as_slice() {
        ["auth", "me"] if get => Verdict::Open,
        ["extensions", "self"] if get => Verdict::Open,
        ["extensions", "self", "events"] if get => Verdict::Needs("events.read"),
        ["extensions", "self", "ack"] if post => Verdict::Needs("events.read"),

        ["projects"] if get => Verdict::Needs("issues.read"),
        ["projects", _] if get => Verdict::Needs("issues.read"),
        [
            "projects",
            _,
            "columns" | "issue-types" | "labels" | "issues",
        ] if get => Verdict::Needs("issues.read"),
        ["projects", _, "issues"] if post => Verdict::Needs("issues.write"),
        ["projects", _, "issues", _] if get => Verdict::Needs("issues.read"),
        ["projects", _, "issues", _] if patch => Verdict::Needs("issues.write"),
        ["projects", _, "issues", _, "events" | "links" | "change"] if get => {
            Verdict::Needs("issues.read")
        }
        [
            "projects",
            _,
            "issues",
            _,
            "change",
            "files" | "diff" | "reviews",
        ] if get => Verdict::Needs("issues.read"),
        ["projects", _, "issues", _, "change", "reviews", _]
        | [
            "projects",
            _,
            "issues",
            _,
            "change",
            "reviews",
            _,
            "comments",
        ] if get => Verdict::Needs("issues.read"),
        ["projects", _, "issues", _, "move" | "archive" | "unarchive"] if post => {
            Verdict::Needs("issues.write")
        }
        ["projects", _, "dependency-graph"] if get => Verdict::Needs("issues.read"),
        ["projects", _, "issues", _, "links"] if post => Verdict::Needs("links.write"),
        ["projects", _, "links", _] if delete => Verdict::Needs("links.write"),

        ["projects", _, "issues", _, "comments"] if get => Verdict::Needs("comments.read"),
        ["projects", _, "issues", _, "comments"] if post => Verdict::Needs("comments.write"),
        ["projects", _, "comments", _] if get => Verdict::Needs("comments.read"),
        ["projects", _, "comments", _] if patch || delete => Verdict::Needs("comments.write"),

        ["projects", _, "automations" | "automation-firings"] if get => {
            Verdict::Needs("automations.manage")
        }
        ["projects", _, "automations"] if post => Verdict::Needs("automations.manage"),
        ["projects", _, "automations", _] if get || patch || delete => {
            Verdict::Needs("automations.manage")
        }
        ["projects", _, "automations", "test"] if post => Verdict::Needs("automations.manage"),
        ["projects", _, "automations", _, "enable" | "disable"] if post => {
            Verdict::Needs("automations.manage")
        }

        ["projects", _, "workflows"] if get || post => Verdict::Needs("workflows.manage"),
        ["projects", _, "workflows", "validate"] if post => Verdict::Needs("workflows.manage"),
        ["projects", _, "workflow-dry-run"] if post => Verdict::Needs("workflows.manage"),
        ["projects", _, "workflows", _, "activity" | "template"] if get => {
            Verdict::Needs("workflows.manage")
        }
        ["projects", _, "workflow-templates", "import"] if post => {
            Verdict::Needs("workflows.manage")
        }
        ["projects", _, "workflows", _] if get || delete || *method == Method::PUT => {
            Verdict::Needs("workflows.manage")
        }
        // Turning one on is left to a person, so no permission covers it.
        ["projects", _, "workflows", _, "disable"] if post => Verdict::Needs("workflows.manage"),

        ["projects", _, "webhooks"] if get || post => Verdict::Needs("webhooks.manage"),
        ["projects", _, "webhooks", _] if get || patch || delete => {
            Verdict::Needs("webhooks.manage")
        }
        [
            "projects",
            _,
            "webhooks",
            _,
            "enable" | "disable" | "rotate-secret" | "ping",
        ] if post => Verdict::Needs("webhooks.manage"),
        ["projects", _, "webhooks", _, "deliveries"] if get => Verdict::Needs("webhooks.manage"),
        ["projects", _, "webhooks", _, "deliveries", _] if get => Verdict::Needs("webhooks.manage"),
        ["projects", _, "webhooks", _, "deliveries", _, "redeliver"] if post => {
            Verdict::Needs("webhooks.manage")
        }

        ["dashboards"] if get || post => Verdict::Needs("dashboards.manage"),
        ["dashboards", "validate"] if post => Verdict::Needs("dashboards.manage"),
        ["dashboards", _] if get || delete || *method == Method::PUT => {
            Verdict::Needs("dashboards.manage")
        }
        ["dashboards", _, "data"] if get => Verdict::Needs("dashboards.manage"),

        ["projects", _, "documents"] if get => Verdict::Needs("documents.read"),
        ["projects", _, "documents"] if post => Verdict::Needs("documents.write"),
        ["projects", _, "documents", "preview"] if post => Verdict::Needs("documents.read"),
        ["projects", _, "documents", _] if get => Verdict::Needs("documents.read"),
        ["projects", _, "documents", _] if patch => Verdict::Needs("documents.write"),
        ["projects", _, "documents", _, "revisions"] if get => Verdict::Needs("documents.read"),
        ["projects", _, "documents", _, "revisions", _] if get => Verdict::Needs("documents.read"),
        [
            "projects",
            _,
            "documents",
            _,
            "move" | "archive" | "unarchive" | "restore" | "links",
        ] if post => Verdict::Needs("documents.write"),
        ["projects", _, "documents", _, "links", _] if delete => Verdict::Needs("documents.write"),

        ["runs"] if get => Verdict::Needs("runs.read"),
        ["runs", _] if get => Verdict::Needs("runs.read"),
        _ => Verdict::Refused,
    }
}

/// What covers an MCP tool, by name.
pub(crate) fn tool_verdict(tool: &str) -> Verdict {
    match tool {
        "get_current_user" => Verdict::Open,
        "list_projects"
        | "get_project"
        | "list_issues"
        | "get_issue"
        | "get_change"
        | "get_change_files"
        | "get_change_diff"
        | "list_reviews"
        | "get_review"
        | "list_review_comments" => Verdict::Needs("issues.read"),
        "create_issue" | "update_issue" | "move_issue" | "archive_issue" | "unarchive_issue" => {
            Verdict::Needs("issues.write")
        }
        "list_comments" => Verdict::Needs("comments.read"),
        "add_comment" | "edit_comment" | "delete_comment" => Verdict::Needs("comments.write"),
        "link_issues" | "unlink_issues" => Verdict::Needs("links.write"),
        "list_documents" | "get_document" => Verdict::Needs("documents.read"),
        "create_document" | "update_document" => Verdict::Needs("documents.write"),
        "list_webhooks"
        | "get_webhook"
        | "create_webhook"
        | "update_webhook"
        | "enable_webhook"
        | "disable_webhook"
        | "delete_webhook"
        | "list_webhook_deliveries" => Verdict::Needs("webhooks.manage"),
        _ => Verdict::Refused,
    }
}

impl Verdict {
    /// `403` naming the missing permission, or the reason nothing helps.
    pub(crate) fn check(&self, grant: &Grant) -> Result<(), ApiError> {
        match self {
            Verdict::Open => Ok(()),
            Verdict::Needs(permission) if grant.may(permission) => Ok(()),
            Verdict::Needs(permission) => Err(forbidden(format!(
                "this extension lacks the permission {permission}"
            ))),
            Verdict::Refused => Err(forbidden(
                "extensions cannot use this endpoint; see docs/extensions.md for what they can call"
                    .to_string(),
            )),
        }
    }
}

pub(crate) fn check_rest(grant: &Grant, method: &Method, path: &str) -> Result<(), ApiError> {
    rest_verdict(method, path).check(grant)
}

// ---- owner endpoints ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegisterQuery {
    /// `latest` (default): only events after registration. `beginning`: every event.
    start: Option<StartAt>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum StartAt {
    Beginning,
    Latest,
}

pub(crate) async fn register(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    ApiQuery(query): ApiQuery<RegisterQuery>,
    ApiJson(manifest): ApiJson<Manifest>,
) -> ApiResult<Response> {
    let start = match query.start.unwrap_or(StartAt::Latest) {
        StartAt::Beginning => Start::Beginning,
        StartAt::Latest => Start::Latest,
    };
    idem::secret(&store, StatusCode::CREATED, move |tx| {
        extensions::register(tx, now_millis(), &principal, &manifest, start)
    })
    .await
    .map(no_store)
}

pub(crate) async fn list(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| extensions::list_extensions(c, &principal))
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn get(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| extensions::get_for(c, &principal, id))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn permissions() -> Json<serde_json::Value> {
    let list: Vec<_> = extensions::PERMISSIONS
        .iter()
        .map(|(name, description)| json!({ "name": name, "description": description }))
        .collect();
    Json(json!({
        "api_version": extensions::API_VERSION,
        "supported_api_versions": extensions::SUPPORTED_API_VERSIONS,
        "permissions": list,
    }))
}

pub(crate) async fn update(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    ApiJson(manifest): ApiJson<Manifest>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        extensions::update_manifest(tx, now_millis(), &principal, id, &manifest)
    })
    .await
}

pub(crate) async fn enable(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        extensions::set_enabled(tx, now_millis(), &principal, id, true)
    })
    .await
}

pub(crate) async fn disable(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        extensions::set_enabled(tx, now_millis(), &principal, id, false)
    })
    .await
}

pub(crate) async fn rotate_key(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    idem::secret(&store, StatusCode::OK, move |tx| {
        extensions::rotate_key(tx, now_millis(), &principal, id)
    })
    .await
    .map(no_store)
}

pub(crate) async fn delete(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        extensions::delete(tx, now_millis(), &principal, id)
    })
    .await
}

// ---- the extension's own endpoints ----

fn own_grant(access: &Access) -> Result<Arc<Grant>, ApiError> {
    match access {
        Access::Extension(grant) => Ok(Arc::clone(grant)),
        _ => Err(forbidden(
            "these endpoints belong to an extension; call them with an extension's key".into(),
        )),
    }
}

/// Its own manifest, granted permissions and cursor.
pub(crate) async fn describe(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
) -> ApiResult<Response> {
    let grant = own_grant(&access)?;
    let (found, cursor) = store
        .read(move |c| {
            let found = extensions::get_extension(c, grant.id)?;
            let cursor =
                aurora_store::events::get_cursor(c, &extensions::cursor_name(&grant.name))?;
            Ok((found, cursor))
        })
        .await?;
    Ok(Json(json!({
        "extension": found,
        "cursor": cursor,
        "api_version": extensions::API_VERSION,
        "supported_api_versions": extensions::SUPPORTED_API_VERSIONS,
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventsQuery {
    after: Option<i64>,
    limit: Option<i64>,
}

pub(crate) async fn events(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    ApiQuery(query): ApiQuery<EventsQuery>,
) -> ApiResult<Response> {
    let grant = own_grant(&access)?;
    let delivery = store
        .read(move |c| extensions::deliver(c, &grant, query.after, query.limit))
        .await?;
    if !delivery.events.is_empty() {
        aurora_store::failpoints::hit(aurora_store::failpoints::Point::BeforeEventDelivery);
    }
    Ok(Json(delivery).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AckBody {
    up_to: i64,
}

pub(crate) async fn ack(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    ApiJson(body): ApiJson<AckBody>,
) -> ApiResult<Response> {
    let grant = own_grant(&access)?;
    idem::json(&store, StatusCode::OK, move |tx| {
        extensions::ack(tx, now_millis(), &grant, body.up_to)
    })
    .await
}
