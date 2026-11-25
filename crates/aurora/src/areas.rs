//! REST handlers for the areas an issue touches and the plan of tasks that
//! can run side by side. The rules live in `aurora_store::areas`.

use aurora_store::areas;
use aurora_store::auth::{Principal, Role};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::idem;
use crate::routes::{ApiJson, ApiResult};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AreasBody {
    areas: Vec<String>,
}

/// The areas of an issue and what its latest run with changes did against them.
pub(crate) async fn get_areas(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let check = store
        .read(move |c| areas::check_issue(c, &key, number))
        .await?;
    Ok(Json(check).into_response())
}

/// Replaces the areas of an issue; answers like [`get_areas`].
pub(crate) async fn put_areas(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<AreasBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        areas::set_areas(tx, now_millis(), &actor, &key, number, &body.areas)?;
        areas::check_issue(tx, &key, number)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MapBody {
    areas: Vec<areas::NamedArea>,
}

/// The project's named areas: `{"areas": [{"name": "@store", "prefixes": [...]}]}`.
pub(crate) async fn get_map(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let map = store.read(move |c| areas::map_of_project(c, &key)).await?;
    Ok(Json(serde_json::json!({ "areas": map })).into_response())
}

/// Replaces the project's whole area map. Owners only (the store refuses the
/// others, agents included).
pub(crate) async fn put_map(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<MapBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let map = areas::set_map(tx, now_millis(), &actor, &key, &body.areas)?;
        Ok(serde_json::json!({ "areas": map }))
    })
    .await
}

/// Which open tasks of the project could run at the same time, which must wait.
pub(crate) async fn get_parallel(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let plan = store.read(move |c| areas::parallel_plan(c, &key)).await?;
    Ok(Json(plan).into_response())
}

/// A person releases a held run. Agents cannot: the hold exists to protect
/// work from them.
pub(crate) async fn override_hold(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<crate::runner::Runner>>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    if principal.role == Role::Agent {
        return Err(StoreError::from(Rejection::Forbidden(
            "agents cannot release a held run".into(),
        ))
        .into());
    }
    let user = principal;
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        areas::override_hold(tx, now_millis(), &user, id)
    })
    .await?;
    if let Some(runner) = runner {
        runner.wake();
    }
    Ok(response)
}
