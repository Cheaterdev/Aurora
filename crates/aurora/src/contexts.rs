//! REST handlers for agent contexts. The rules live in
//! `aurora_store::contexts`; this module only maps them to HTTP.

use aurora_store::auth::Principal;
use aurora_store::contexts::{self, ContextPatch, NewContext, Rules};
use aurora_store::{Store, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::idem;
use crate::routes::{ApiJson, ApiQuery, ApiResult};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    /// Include archived contexts.
    archived: Option<bool>,
}

pub(crate) async fn list_contexts(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(agent_id): Path<i64>,
    ApiQuery(query): ApiQuery<ListQuery>,
) -> ApiResult<Response> {
    let archived = query.archived.unwrap_or(false);
    let list = store
        .read(move |c| contexts::list_contexts(c, &principal, agent_id, archived))
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn get_rules(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(agent_id): Path<i64>,
) -> ApiResult<Response> {
    let rules = store
        .read(move |c| contexts::get_rules(c, &principal, agent_id))
        .await?;
    Ok(Json(rules).into_response())
}

/// Replaces the agent's rules and default context name.
pub(crate) async fn set_rules(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(agent_id): Path<i64>,
    ApiJson(rules): ApiJson<Rules>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        contexts::set_rules(tx, now_millis(), &principal, agent_id, rules)
    })
    .await
}

pub(crate) async fn create_context(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(agent_id): Path<i64>,
    ApiJson(new): ApiJson<NewContext>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        contexts::create_context(tx, now_millis(), &principal, agent_id, new)
    })
    .await
}

pub(crate) async fn get_context(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let context = store
        .read(move |c| contexts::get_context(c, &principal, id))
        .await?;
    Ok(Json(context).into_response())
}

pub(crate) async fn update_context(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    ApiJson(patch): ApiJson<ContextPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        contexts::update_context(tx, now_millis(), &principal, id, patch)
    })
    .await
}

/// Removes the context's build folders after the change that made them
/// useless was committed. Safe to repeat; a failure is logged and never fails
/// the request, because the folder only holds a cache.
pub(crate) async fn clear_build_folder(store: &Store, context_id: i64) {
    let data_dir = crate::transcript::data_dir(store);
    let removed = tokio::task::spawn_blocking(move || {
        aurora_exec::build::remove_context(&data_dir, context_id)
    })
    .await;
    match removed {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::warn!(context = context_id, error = %err, "could not remove the build folder of a context");
        }
        Err(_) => tracing::warn!(
            context = context_id,
            "removing a build folder failed unexpectedly"
        ),
    }
}

pub(crate) async fn reset_context(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let reply = idem::json(&store, StatusCode::OK, move |tx| {
        contexts::reset_context(tx, now_millis(), &principal, id)
    })
    .await?;
    if reply.status().is_success() {
        clear_build_folder(&store, id).await;
    }
    Ok(reply)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApproveBody {
    /// The version of the instructions the person read.
    version: i64,
}

/// A person approves the instructions an agent wrote. Agents are refused.
pub(crate) async fn approve_instructions(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<ApproveBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        contexts::approve_instructions(tx, now_millis(), &principal, id, body.version)
    })
    .await
}

/// Deletes an archived or never-used context. `409` for a used, unarchived
/// one and while a run of it is queued or going.
pub(crate) async fn delete_context(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let reply = idem::empty(&store, move |tx| {
        contexts::delete_context(tx, now_millis(), &principal, id)
    })
    .await?;
    if reply.status().is_success() {
        clear_build_folder(&store, id).await;
    }
    Ok(reply)
}

pub(crate) async fn archive_context(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        contexts::archive_context(tx, now_millis(), &principal, id)
    })
    .await
}
