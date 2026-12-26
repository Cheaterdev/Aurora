//! The coordinator's background task and its API. The rules are
//! `aurora_store::coordinator`; this wakes them on events, launches what they
//! started, and serves `GET`/`PUT /projects/{key}/coordinator`.

use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::coordinator::{self, Change, Request, Starter, Step};
use aurora_store::runs::{Created, RunReason, RunStatus};
use aurora_store::rusqlite::Transaction;
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use tokio::task::JoinHandle;

use crate::Runner;
use crate::idem;
use crate::routes::{ApiJson, ApiResult};
use crate::runner::StartRequest;

/// How long the task sleeps when it has caught up with the log.
const IDLE: Duration = Duration::from_millis(250);
const DAY_MILLIS: i64 = 86_400_000;
const SWEEP_MILLIS: i64 = 60_000;

impl Starter for Runner {
    fn start(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &Request<'_>,
    ) -> Result<Created, StoreError> {
        self.create_in_tx(
            tx,
            now,
            &StartRequest {
                agent_id: request.agent_id,
                project: request.project.to_string(),
                number: request.number,
                reason: RunReason::Assigned,
                trigger_event_id: request.trigger_event_id,
                comment_id: None,
                actor: Some(request.actor),
                message: None,
                base_branch: None,
                context_id: None,
                context_name: None,
                fresh: false,
            },
        )
    }
}

fn launch(runner: &Runner, started: Vec<Created>) {
    for created in started {
        if created.run.status == RunStatus::Queued {
            runner.wake();
        }
        runner.launch(created);
    }
}

/// Starts the coordinator. It writes events, so the caller aborts it before the
/// store closes; an aborted pass loses nothing (one batch, one transaction).
pub async fn spawn(store: Store, runner: Runner) -> Result<JoinHandle<()>, StoreError> {
    store
        .write_background(|tx| coordinator::register_consumer(tx, now_millis()))
        .await?;
    Ok(tokio::spawn(async move {
        let mut failing = false;
        // The day of the last pass over every project; none yet at start-up.
        let mut day = None;
        let mut swept = 0;
        loop {
            let today = now_millis() / DAY_MILLIS;
            // A card that stalls sends no event either.
            let whole = day != Some(today) || now_millis() - swept >= SWEEP_MILLIS;
            let starter = runner.clone();
            let step = store
                .write_background(move |tx| {
                    let now = now_millis();
                    if whole {
                        Ok(Step {
                            more: true,
                            started: coordinator::run_all(tx, now, &starter)?,
                        })
                    } else {
                        coordinator::step(tx, now, &starter)
                    }
                })
                .await;
            match step {
                Ok(step) => {
                    failing = false;
                    day = Some(today);
                    if whole {
                        swept = now_millis();
                    }
                    launch(&runner, step.started);
                    if step.more {
                        continue;
                    }
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    if !failing {
                        tracing::warn!(error = %err, "the coordinator could not go on; retrying");
                    }
                    failing = true;
                }
            }
            tokio::time::sleep(IDLE).await;
        }
    }))
}

/// `{state, daily_limit, started_today, waiting: [{number, title, why}]}`.
pub(crate) async fn get_coordinator(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let overview = store
        .read(move |c| coordinator::overview(c, &key, now_millis()))
        .await?;
    Ok(Json(overview).into_response())
}

/// Switches, pauses or sets the daily limit (the owner only).
pub(crate) async fn put_coordinator(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<Change>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        coordinator::set(tx, now_millis(), &actor, &key, body)
    })
    .await
}
