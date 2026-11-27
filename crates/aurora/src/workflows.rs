//! Agent workflows over HTTP. The model, the checks and the permissions live
//! in `aurora_store::workflows`; this module maps them to routes.

use aurora_store::auth::Principal;
use aurora_store::workflows::{self, Draft, Edit};
use aurora_store::{Store, now_millis, workflow_engine};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::idem;
use crate::routes::{ApiJson, ApiQuery, ApiResult};

pub(crate) async fn list(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| workflows::list_workflows(c, &principal, &key))
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn get(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let workflow = store
        .read(move |c| workflows::get_workflow(c, &principal, &key, &name))
        .await?;
    Ok(Json(workflow).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActivityQuery {
    before: Option<i64>,
    limit: Option<i64>,
}

pub(crate) async fn activity(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    ApiQuery(query): ApiQuery<ActivityQuery>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| {
            workflow_engine::activity(c, &principal, &key, &name, query.before, query.limit)
        })
        .await?;
    Ok(Json(list).into_response())
}

/// Changes nothing, so it needs no request id.
pub(crate) async fn validate(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(draft): ApiJson<Draft>,
) -> ApiResult<Response> {
    let report = store
        .read(move |c| workflows::check_draft(c, &principal, &key, draft))
        .await?;
    Ok(Json(report).into_response())
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(draft): ApiJson<Draft>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        workflows::create_workflow(tx, now_millis(), &principal, &key, draft)
    })
    .await
}

pub(crate) async fn update(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    ApiJson(edit): ApiJson<Edit>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        workflows::update_workflow(tx, now_millis(), &principal, &key, &name, edit)
    })
    .await
}

pub(crate) async fn delete(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        workflows::delete_workflow(tx, now_millis(), &principal, &key, &name)
    })
    .await
}

pub(crate) async fn enable(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        workflows::set_enabled(tx, now_millis(), &principal, &key, &name, true)
    })
    .await
}

pub(crate) async fn confirm_firing(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        workflow_engine::confirm(tx, now_millis(), &principal, &key, id)
    })
    .await
}

pub(crate) async fn reject_firing(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        workflow_engine::reject(tx, now_millis(), &principal, &key, id)
    })
    .await
}

pub(crate) async fn dismiss_firing(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        workflow_engine::dismiss(tx, now_millis(), &principal, &key, id)
    })
    .await
}

pub(crate) async fn disable(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        workflows::set_enabled(tx, now_millis(), &principal, &key, &name, false)
    })
    .await
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use crate::extensions::{Verdict, rest_verdict};

    #[test]
    fn an_extension_needs_the_permission_and_never_turns_a_workflow_on() {
        let base = "/api/v1/projects/TRK/workflows";
        for (method, rest) in [
            (Method::GET, ""),
            (Method::POST, ""),
            (Method::POST, "/validate"),
            (Method::GET, "/build"),
            (Method::GET, "/build/activity"),
            (Method::PUT, "/build"),
            (Method::DELETE, "/build"),
            (Method::POST, "/build/disable"),
        ] {
            assert_eq!(
                rest_verdict(&method, &format!("{base}{rest}")),
                Verdict::Needs("workflows.manage"),
                "{method} {rest}"
            );
        }
        for rest in [
            "/build/enable",
            "/firings/1/confirm",
            "/firings/1/reject",
            "/firings/1/dismiss",
        ] {
            assert_eq!(
                rest_verdict(&Method::POST, &format!("{base}{rest}")),
                Verdict::Refused,
                "{rest}"
            );
        }
    }
}
