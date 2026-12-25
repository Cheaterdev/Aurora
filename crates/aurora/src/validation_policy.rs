//! REST handlers for reading the validation policy, which
//! `aurora_store::validation_policy` works out from the workflows.

use aurora_store::Store;
use aurora_store::validation_policy;
use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};

use crate::routes::ApiResult;

pub(crate) async fn get_project(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| validation_policy::project_policy(c, &key))
        .await?;
    Ok(Json(found).into_response())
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
