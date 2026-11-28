//! The REST routes of ideas. Who may do what is decided by the store
//! (`aurora_store::ideas`); the project allow-list of an agent is checked by
//! the authentication layer.

use aurora_store::auth::Principal;
use aurora_store::ideas::{
    self, IdeaPatch, LinkKind, NewIdea, NewRequirement, RequirementPatch, StageMove,
};
use aurora_store::{Store, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::idem;
use crate::routes::{ApiJson, ApiResult};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkBody {
    kind: LinkKind,
    to: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentBody {
    document_id: i64,
}

pub(crate) async fn list(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let list = store.read(move |c| ideas::list_ideas(c, &key)).await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NewIdea>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::create_idea(tx, now_millis(), &actor, &key, body)
    })
    .await
}

pub(crate) async fn read(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let idea = store
        .read(move |c| ideas::get_idea(c, &key, number))
        .await?;
    Ok(Json(idea).into_response())
}

pub(crate) async fn update(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<IdeaPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::update_idea(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

pub(crate) async fn move_stage(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<StageMove>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::move_stage(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

pub(crate) async fn add_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NewRequirement>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::add_requirement(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

pub(crate) async fn update_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<RequirementPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::update_requirement(tx, now_millis(), &actor, &key, number, id, body)
    })
    .await
}

pub(crate) async fn remove_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        ideas::remove_requirement(tx, now_millis(), &actor, &key, number, id)
    })
    .await
}

/// Every link between the ideas of a project: the idea graph.
pub(crate) async fn links(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let links = store.read(move |c| ideas::list_links(c, &key)).await?;
    Ok(Json(links).into_response())
}

pub(crate) async fn add_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<LinkBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::add_link(tx, now_millis(), &actor, &key, number, body.kind, body.to)
    })
    .await
}

pub(crate) async fn remove_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        ideas::remove_link(tx, now_millis(), &actor, &key, number, id)
    })
    .await
}

pub(crate) async fn add_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<DocumentBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::add_document(tx, now_millis(), &actor, &key, number, body.document_id)
    })
    .await
}

pub(crate) async fn remove_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        ideas::remove_document(tx, now_millis(), &actor, &key, number, id)
    })
    .await
}

pub(crate) async fn approvers(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let list = store.read(move |c| ideas::list_approvers(c, &key)).await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn add_approver(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, user)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::set_approver(tx, now_millis(), &actor, &key, user, true)
    })
    .await
}

pub(crate) async fn remove_approver(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, user)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::set_approver(tx, now_millis(), &actor, &key, user, false)
    })
    .await
}
