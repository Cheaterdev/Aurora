//! REST handlers for a project's test definitions. The rules live in
//! `aurora_store::test_definitions`.

use aurora_store::auth::Principal;
use aurora_store::test_definitions::{self, NewTestDefinition, TestDefinitionPatch};
use aurora_store::{Store, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::json;

use crate::idem;
use crate::routes::{ApiJson, ApiResult};

pub(crate) async fn list(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let found = store.read(move |c| test_definitions::list(c, &key)).await?;
    Ok(Json(json!({ "test_definitions": found })).into_response())
}

pub(crate) async fn get(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| test_definitions::get(c, &key, id))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(new): ApiJson<NewTestDefinition>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        test_definitions::create(tx, now_millis(), &actor, &key, new)
    })
    .await
}

pub(crate) async fn update(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(patch): ApiJson<TestDefinitionPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        test_definitions::update(tx, now_millis(), &actor, &key, id, patch)
    })
    .await
}

pub(crate) async fn delete(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        test_definitions::delete(tx, now_millis(), &actor, &key, id)
    })
    .await
}
