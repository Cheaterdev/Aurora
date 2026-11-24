//! Automations over HTTP, and the background task that runs them. The rules,
//! the condition grammar and the firing live in `aurora_store::automations`;
//! this module maps them to routes and keeps the consumer going.

use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::automations::{self, Limits, NewRule, RulePatch, TestRequest};
use aurora_store::runs::RunStatus;
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use tokio::task::JoinHandle;

use crate::Runner;
use crate::idem;
use crate::routes::{ApiJson, ApiQuery, ApiResult};

/// How long the consumer sleeps when it has caught up.
const IDLE: Duration = Duration::from_millis(250);

/// Starts the consumer. It writes events, so the caller aborts it before the
/// store closes; an aborted pass loses nothing (one event, one transaction).
///
/// `start_agent` starts runs through `runner`; their processes are launched
/// after the transaction that created them has committed.
pub async fn spawn(
    store: Store,
    limits: Limits,
    runner: Runner,
) -> Result<JoinHandle<()>, StoreError> {
    store
        .write_background(|tx| automations::register_consumer(tx, now_millis()))
        .await?;
    Ok(tokio::spawn(async move {
        let mut failing = false;
        loop {
            let starter = runner.clone();
            let more = store
                .write_background(move |tx| {
                    automations::step_with(tx, now_millis(), limits, &starter)
                })
                .await;
            match more {
                Ok((more, started)) => {
                    failing = false;
                    for created in started {
                        if created.run.status == RunStatus::Queued {
                            runner.wake();
                        }
                        runner.launch(created);
                    }
                    if more {
                        continue;
                    }
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    if !failing {
                        tracing::warn!(error = %err, "automations could not process an event; retrying");
                    }
                    failing = true;
                }
            }
            tokio::time::sleep(IDLE).await;
        }
    }))
}

pub(crate) async fn list_rules(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let rules = store
        .read(move |c| automations::list_rules(c, &key))
        .await?;
    Ok(Json(rules).into_response())
}

pub(crate) async fn create_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(new): ApiJson<NewRule>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        automations::create_rule(tx, now_millis(), &principal, &key, new)
    })
    .await
}

pub(crate) async fn get_rule(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let rule = store
        .read(move |c| automations::get_rule(c, &key, id))
        .await?;
    Ok(Json(rule).into_response())
}

pub(crate) async fn update_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(patch): ApiJson<RulePatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        automations::update_rule(tx, now_millis(), &principal, &key, id, patch)
    })
    .await
}

pub(crate) async fn delete_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        automations::delete_rule(tx, now_millis(), &principal, &key, id)
    })
    .await
}

pub(crate) async fn enable_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        automations::set_enabled(tx, now_millis(), &principal, &key, id, true)
    })
    .await
}

pub(crate) async fn disable_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        automations::set_enabled(tx, now_millis(), &principal, &key, id, false)
    })
    .await
}

/// The dry run: changes nothing, so it needs no request id.
pub(crate) async fn test_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(request): ApiJson<TestRequest>,
) -> ApiResult<Response> {
    let result = store
        .read(move |c| {
            automations::require_manager_of(c, &principal, &key)?;
            automations::test_rule(c, &key, request)
        })
        .await?;
    Ok(Json(result).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FiringQuery {
    rule: Option<i64>,
    before: Option<i64>,
    limit: Option<i64>,
}

pub(crate) async fn list_firings(
    State(store): State<Store>,
    Path(key): Path<String>,
    ApiQuery(query): ApiQuery<FiringQuery>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| automations::list_firings(c, &key, query.rule, query.before, query.limit))
        .await?;
    Ok(Json(list).into_response())
}
