//! Declarative dashboards over HTTP. The definitions, their checks and the
//! evaluation live in `aurora_store::dashboards`; this module maps them to
//! routes. Reading a dashboard's data respects what the caller's key may see.

use aurora_store::auth::Principal;
use aurora_store::{Store, dashboards, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::Value;

use crate::auth::Access;
use crate::idem;
use crate::routes::{ApiJson, ApiResult};

pub(crate) async fn list(State(store): State<Store>) -> ApiResult<Response> {
    let all = store.read(dashboards::list).await?;
    Ok(Json(all).into_response())
}

pub(crate) async fn get(
    State(store): State<Store>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let found = store.read(move |c| dashboards::get(c, &name)).await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    ApiJson(definition): ApiJson<Value>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        dashboards::create(tx, now_millis(), &principal, &definition)
    })
    .await
}

pub(crate) async fn replace(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
    ApiJson(definition): ApiJson<Value>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        dashboards::replace(tx, now_millis(), &principal, &name, &definition)
    })
    .await
}

pub(crate) async fn delete(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        dashboards::delete(tx, now_millis(), &principal, &name)
    })
    .await
}

/// The data of a dashboard: every widget evaluated now, each with its numbers
/// or its own error. A stored definition that cannot be read answers `200`
/// with `error` set and no widgets.
pub(crate) async fn data(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let allowed = access.allowed().map(<[String]>::to_vec);
    let data = store
        .read(move |c| dashboards::data(c, &name, now_millis(), allowed.as_deref()))
        .await?;
    Ok(Json(data).into_response())
}

/// The dry run: whether a definition would be accepted. Changes nothing, so it
/// takes no request id.
pub(crate) async fn validate(ApiJson(definition): ApiJson<Value>) -> ApiResult<Response> {
    Ok(Json(dashboards::validate(&definition)).into_response())
}
