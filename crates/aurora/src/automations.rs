//! Automation rules over HTTP. A rule is a workflow of action blocks read and
//! written as a rule (`aurora_store::workflows::rule_view`), so the workflow
//! engine is what runs it; this module only maps the operations to routes.

use aurora_store::auth::Principal;
use aurora_store::automations::{self, NewRule, RulePatch, TestRequest};
use aurora_store::workflows::rule_view;
use aurora_store::{Store, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::idem;
use crate::routes::{ApiJson, ApiQuery, ApiResult};

pub(crate) async fn list_rules(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let rules = store.read(move |c| rule_view::list_rules(c, &key)).await?;
    Ok(Json(rules).into_response())
}

pub(crate) async fn create_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(new): ApiJson<NewRule>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        rule_view::create_rule(tx, now_millis(), &principal, &key, new)
    })
    .await
}

pub(crate) async fn get_rule(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let rule = store
        .read(move |c| rule_view::get_rule(c, &key, id))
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
        rule_view::update_rule(tx, now_millis(), &principal, &key, id, patch)
    })
    .await
}

pub(crate) async fn delete_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        rule_view::delete_rule(tx, now_millis(), &principal, &key, id)
    })
    .await
}

pub(crate) async fn enable_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        rule_view::set_enabled(tx, now_millis(), &principal, &key, id, true)
    })
    .await
}

pub(crate) async fn disable_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        rule_view::set_enabled(tx, now_millis(), &principal, &key, id, false)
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
            rule_view::test_rule(c, &key, request)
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
        .read(move |c| rule_view::list_firings(c, &key, query.rule, query.before, query.limit))
        .await?;
    Ok(Json(list).into_response())
}
