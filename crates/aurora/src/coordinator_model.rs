//! Makes the coordinator's model calls and serves their API. What a call may
//! do is `aurora_store::coordinator_model`; this runs the program.
//!
//! The program is the chosen agent's, with the arguments its adapter gives for
//! a call that can only reply: none of the agent's own arguments, no API key,
//! no MCP config, an empty folder. Only what it prints is read.

use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::coordinator_model::{self, Claimed, Ended};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;
use tokio::sync::watch;

use crate::contained::{self, End};
use crate::idem;
use crate::routes::{ApiJson, ApiResult};
use crate::runner::adapter::claude::usage::Feed;
use crate::{Runner, runner};

const IDLE: Duration = Duration::from_millis(500);
const MAX_SECONDS: i64 = 600;
const OUTPUT_BYTES: usize = 512 * 1024;

/// Calls the model for each queued call, one at a time. Runs until the task it
/// is part of is aborted; the program then dies with it.
pub(crate) async fn work(store: Store, runner: Runner, data_dir: PathBuf) {
    if let Err(err) = store
        .write_background(|tx| coordinator_model::interrupt(tx, now_millis()))
        .await
    {
        tracing::warn!(error = %err, "could not close the model calls left running");
    }
    let mut failing = false;
    loop {
        match next(&store, &runner, &data_dir).await {
            Ok(true) => {
                failing = false;
                continue;
            }
            Ok(false) => failing = false,
            Err(StoreError::Closed) => return,
            Err(err) => {
                if !failing {
                    tracing::warn!(error = %err, "the coordinator's model calls stopped; retrying");
                }
                failing = true;
            }
        }
        tokio::time::sleep(IDLE).await;
    }
}

/// One queued call from start to end; false when there was none.
async fn next(store: &Store, runner: &Runner, data_dir: &FsPath) -> Result<bool, StoreError> {
    let claimed = store
        .write_background(|tx| coordinator_model::claim(tx, now_millis()))
        .await?;
    let Some(claimed) = claimed else {
        return Ok(false);
    };
    let call_id = claimed.call_id;
    let folder = data_dir.join("coordinator").join(call_id.to_string());
    let ended = call(&claimed, &folder).await;
    if let Err(err) = tokio::fs::remove_dir_all(&folder).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %err, "could not remove a model call's folder");
    }
    let starter = runner.clone();
    let started = store
        .write_background(move |tx| {
            coordinator_model::finish(tx, now_millis(), call_id, ended, &starter)
        })
        .await?;
    crate::coordinator::launch(runner, started);
    Ok(true)
}

fn failed(why: impl Into<String>) -> Ended {
    Ended {
        said: Err(why.into()),
        cost_micros: None,
    }
}

async fn call(claimed: &Claimed, folder: &FsPath) -> Ended {
    let engine = &claimed.engine;
    let adapter = runner::adapter::for_agent(engine.tool.as_deref(), &engine.command);
    let Some((adapter, judge_args)) = adapter.and_then(|a| a.judge_args.map(|args| (a, args)))
    else {
        return failed("the program cannot be kept from acting on its own");
    };
    let resolved = match aurora_exec::platform::resolve_command(
        &engine.command,
        std::env::var_os("PATH"),
        std::env::var("PATHEXT").ok(),
    ) {
        Ok(resolved) => resolved,
        Err(why) => return failed(why),
    };
    if let Err(err) = tokio::fs::create_dir_all(folder).await {
        return failed(format!("could not create the call's folder: {err}"));
    }
    let mut command = Command::new(resolved.path);
    contained::inherit_env(&mut command);
    command
        .args(judge_args(&engine.model, engine.max_cost_micros))
        .current_dir(folder);
    let limit = engine.timeout_seconds.clamp(1, MAX_SECONDS);
    let (_stop, mut stopped) = watch::channel(false);
    let finished = contained::run_with_input(
        command,
        Some(claimed.message.clone()),
        Duration::from_secs(u64::try_from(limit).unwrap_or(1)),
        &mut stopped,
        OUTPUT_BYTES,
        |_| async {},
    )
    .await;
    let feed = Feed::new(Some(adapter));
    feed.push(finished.tail.as_bytes());
    let cost_micros = feed.finish().and_then(|usage| usage.cost_micros);
    let said = match finished.end {
        End::NotStarted(why) => Err(why),
        End::TimedOut => Err(format!("no reply within {limit} seconds")),
        End::Stopped => Err("the server stopped".to_string()),
        End::Exited(Ok(status)) if status.success() => {
            runner::answer_of(Some(adapter), feed.last_words(), &finished.tail)
                .ok_or_else(|| "the program ended without a reply".to_string())
        }
        End::Exited(Ok(status)) => Err(format!("the program ended with {status}")),
        End::Exited(Err(err)) => Err(format!("could not wait for the program: {err}")),
    };
    Ended { said, cost_micros }
}

/// `{calls: [...]}`, the newest ones, oldest first.
pub(crate) async fn get_calls(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let calls = store
        .read(move |c| coordinator_model::calls(c, &key))
        .await?;
    Ok(Json(json!({ "calls": calls })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Question {
    question: String,
}

/// Asks the coordinator (the owner only).
pub(crate) async fn post_call(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<Question>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        coordinator_model::ask(tx, now_millis(), &actor, &key, &body.question)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Decision {
    accepted: bool,
}

/// Accepts or refuses a proposed card (the owner only).
pub(crate) async fn put_proposal(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<Decision>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        coordinator_model::decide(tx, now_millis(), &actor, &key, number, body.accepted)
    })
    .await
}
