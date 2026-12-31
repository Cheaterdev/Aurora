//! REST handlers for a card's chats. The rules live in
//! `aurora_store::card_chats`; this maps them to HTTP and starts the runs.

use std::sync::{Arc, Mutex, PoisonError};

use aurora_store::agents::NewAgent;
use aurora_store::auth::Principal;
use aurora_store::card_chats::planning;
use aurora_store::runs::Created;
use aurora_store::rusqlite::Transaction;
use aurora_store::{Store, StoreError, card_chats, now_millis};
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

/// The run that starts the planning of a new idea, when `chat_id` is one whose
/// team has a tool to run; see [`planning::is_unstarted`].
fn start_planning(
    tx: &Transaction<'_>,
    runner: &Runner,
    principal: &Principal,
    chat_id: i64,
    agent_id: i64,
) -> Result<Option<Created>, StoreError> {
    if !planning::is_unstarted(tx, chat_id)? || ai_tools::missing(tx, agent_id)?.is_some() {
        return Ok(None);
    }
    runner
        .chat_in_tx(
            tx,
            now_millis(),
            principal,
            chat_id,
            planning::FIRST_MESSAGE,
        )
        .map(Some)
}

/// Where a transaction leaves the run it made, for [`launch`].
type Slot = Arc<Mutex<Option<Created>>>;

fn keep(slot: &Slot, created: Option<Created>) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = created;
}

/// Starts the program of the run, after the commit; a replayed request left
/// none.
fn launch(runner: Option<Runner>, slot: &Slot) {
    let created = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let (Some(runner), Some(created)) = (runner, created) {
        runner.wake();
        runner.launch(created);
    }
}

pub(crate) async fn open(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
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
    let applied = Slot::default();
    let slot = applied.clone();
    let creator = runner.clone();
    let response = idem::json(&store, StatusCode::CREATED, move |tx| {
        let now = now_millis();
        let chat = match defaults {
            Some(defaults) => planning::open_planner(tx, now, &principal, &key, number, defaults),
            None => card_chats::open(tx, now, &principal, &key, number, body.agent),
        }?;
        if let Some(runner) = &creator {
            let created = start_planning(tx, runner, &principal, chat.id, chat.agent_id)?;
            keep(&slot, created);
        }
        Ok(chat)
    })
    .await?;
    launch(runner, &applied);
    Ok(response)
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
    let applied = Slot::default();
    let slot = applied.clone();
    let creator = runner.clone();
    let response = idem::json(&store, StatusCode::CREATED, move |tx| {
        let created = creator.chat_in_tx(tx, now_millis(), &principal, id, &body.body)?;
        keep(&slot, Some(created));
        card_chats::detail(tx, principal.user_id, id)
    })
    .await?;
    launch(Some(runner), &applied);
    Ok(response)
}

/// Sets a team's AI tool from the plan it is to build (see [`ai_tools::set`]).
pub(crate) async fn set_team_tool(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<ToolBody>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        ai_tools::set(tx, now_millis(), &principal, id, &body.choice)
    })
    .await
}

/// Sets the planner's AI tool from its chat (see [`ai_tools::choose`]), and
/// starts the planning that waited for it.
pub(crate) async fn choose_tool(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<ToolBody>,
) -> ApiResult<Response> {
    let applied = Slot::default();
    let slot = applied.clone();
    let creator = runner.clone();
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        let detail = ai_tools::choose(tx, now_millis(), &principal, id, &body.choice)?;
        if let Some(runner) = &creator {
            let created = start_planning(tx, runner, &principal, id, detail.chat.agent_id)?;
            if created.is_some() {
                keep(&slot, created);
                return card_chats::detail(tx, principal.user_id, id);
            }
        }
        Ok(detail)
    })
    .await?;
    launch(runner, &applied);
    Ok(response)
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
