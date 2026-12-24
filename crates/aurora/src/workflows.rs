//! Agent workflows over HTTP. The model, the checks and the permissions live
//! in `aurora_store::workflows`; this module maps them to routes.

use std::sync::{Arc, Mutex};

use aurora_store::auth::Principal;
use aurora_store::workflow_templates::{self, ExportOptions, Import};
use aurora_store::workflows::{self, AcceptPlan, Draft, Edit, PauseRequest};
use aurora_store::{Store, now_millis, workflow_engine};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::routes::{ApiJson, ApiQuery, ApiResult};
use crate::{Runner, idem};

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportQuery {
    name: Option<String>,
    version: Option<i64>,
    description: Option<String>,
}

pub(crate) async fn export_template(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    ApiQuery(query): ApiQuery<ExportQuery>,
) -> ApiResult<Response> {
    let options = ExportOptions {
        name: query.name,
        version: query.version,
        description: query.description,
    };
    let template = store
        .read(move |c| workflow_templates::export(c, &principal, &key, &name, options))
        .await?;
    Ok(Json(template).into_response())
}

pub(crate) async fn import_template(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(request): ApiJson<Import>,
) -> ApiResult<Response> {
    idem::json_status(&store, move |tx| {
        let done = workflow_templates::import(tx, now_millis(), &principal, &key, request)?;
        // An offered or applied update makes no new workflow.
        let status = if done.update.is_some() {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        Ok((status, done))
    })
    .await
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

/// What the action blocks would do; changes nothing, so it needs no request id.
pub(crate) async fn dry_run(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(request): ApiJson<workflow_engine::DryRunRequest>,
) -> ApiResult<Response> {
    let result = store
        .read(move |c| workflow_engine::dry_run(c, &principal, &key, request))
        .await?;
    Ok(Json(result).into_response())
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

/// The runs a `stop_runs` pause canceled are ended like any canceled run: the
/// process tree is stopped right after the commit. A repeated request id gets
/// the first answer and stops nothing.
pub(crate) async fn pause(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
    Path((key, name)): Path<(String, String)>,
    ApiJson(request): ApiJson<PauseRequest>,
) -> ApiResult<Response> {
    let stopped = Arc::new(Mutex::new(Vec::new()));
    let slot = stopped.clone();
    let user = principal.user_id;
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        let paused = workflows::pause(tx, now_millis(), &principal, &key, &name, request)?;
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = paused.stopped_runs.clone();
        Ok(paused)
    })
    .await?;
    let stopped = std::mem::take(&mut *stopped.lock().unwrap_or_else(|p| p.into_inner()));
    if let Some(runner) = runner
        && !stopped.is_empty()
    {
        runner.wake();
        for id in stopped {
            runner.stop_process(id, Some(user)).await;
        }
    }
    Ok(response)
}

pub(crate) async fn resume(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
    Path((key, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        workflows::resume(tx, now_millis(), &principal, &key, &name)
    })
    .await?;
    // Held runs may start now.
    if let Some(runner) = runner {
        runner.wake();
    }
    Ok(response)
}

pub(crate) async fn accept_plan(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    ApiJson(request): ApiJson<AcceptPlan>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        workflows::accept_plan(tx, now_millis(), &principal, &key, &name, request)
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
            (Method::GET, "/build/template"),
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
        for rest in ["workflow-templates/import", "workflow-dry-run"] {
            assert_eq!(
                rest_verdict(&Method::POST, &format!("/api/v1/projects/TRK/{rest}")),
                Verdict::Needs("workflows.manage"),
                "{rest}"
            );
        }
        for rest in [
            "/build/enable",
            "/build/pause",
            "/build/resume",
            "/build/plan/accept",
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
