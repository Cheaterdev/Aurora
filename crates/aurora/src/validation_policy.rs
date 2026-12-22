//! REST handlers for the validation policy. The rules live in
//! `aurora_store::validation_policy`.

use aurora_store::auth::Principal;
use aurora_store::validation_policy::{self, Rule};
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
pub(crate) struct ScopeBody {
    area: Option<String>,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskBody {
    rules: Vec<Rule>,
}

pub(crate) async fn get_project(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| validation_policy::project_policy(c, &key))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn put_project(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<ScopeBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        validation_policy::set_rules(
            tx,
            now_millis(),
            &actor,
            &key,
            body.area.as_deref(),
            &body.rules,
        )
    })
    .await
}

pub(crate) async fn get_task(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| validation_policy::task_policy(c, &key, number))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn put_task(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<TaskBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        validation_policy::set_task_rules(tx, now_millis(), &actor, &key, number, &body.rules)
    })
    .await
}
