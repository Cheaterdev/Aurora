//! REST handlers for a card's chats. The rules live in
//! `aurora_store::card_chats`; this maps them to HTTP and starts the runs.

use std::sync::{Arc, Mutex, PoisonError};

use aurora_store::agents::NewAgent;
use aurora_store::auth::Principal;
use aurora_store::card_chats::planning;
use aurora_store::runs::Created;
use aurora_store::{Store, card_chats, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::Runner;
use crate::claude_args::{self, Settings};
use crate::routes::{ApiError, ApiJson, ApiResult};
use crate::{ai_tools, idem};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpenBody {
    agent: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SayBody {
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolBody {
    choice: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RulesBody {
    rules: String,
}

pub(crate) async fn open(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<OpenBody>,
) -> ApiResult<Response> {
    let defaults = if body.agent == planning::NEW_PLANNER {
        let args = claude_args::build(&Settings::for_new_agent(), None)
            .map_err(|why| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why))?;
        Some(NewAgent {
            command: "claude".into(),
            args,
            ..NewAgent::default()
        })
    } else {
        None
    };
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let now = now_millis();
        match defaults {
            Some(defaults) => planning::open_planner(tx, now, &principal, &key, number, defaults),
            None => card_chats::open(tx, now, &principal, &key, number, body.agent),
        }
    })
    .await
}

pub(crate) async fn get(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let detail = store
        .read(move |c| card_chats::detail(c, principal.user_id, id))
        .await?;
    Ok(Json(detail).into_response())
}

/// Keeps the message and creates its run in one transaction; the program
/// starts after the commit, and not for a replayed request.
pub(crate) async fn say(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<SayBody>,
) -> ApiResult<Response> {
    let runner = runner.ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "the runner is not running on this server",
        )
    })?;
    let applied: Arc<Mutex<Option<Created>>> = Arc::new(Mutex::new(None));
    let slot = applied.clone();
    let creator = runner.clone();
    let response = idem::json(&store, StatusCode::CREATED, move |tx| {
        let created = creator.chat_in_tx(tx, now_millis(), &principal, id, &body.body)?;
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(created);
        card_chats::detail(tx, principal.user_id, id)
    })
    .await?;
    let created = applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(created) = created {
        runner.wake();
        runner.launch(created);
    }
    Ok(response)
}

/// Sets the planner's AI tool from its chat; see [`ai_tools::choose`].
pub(crate) async fn choose_tool(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<ToolBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ai_tools::choose(tx, now_millis(), &principal, id, &body.choice)
    })
    .await
}

pub(crate) async fn set_rules(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<RulesBody>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        card_chats::set_rules(tx, now_millis(), &principal, id, &body.rules)
    })
    .await
}
