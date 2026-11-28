//! A person's own notifications over the API.

use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::{Store, StoreError, notifications, now_millis, removal, triage};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;
use tokio::task::JoinHandle;

use crate::idem;
use crate::routes::{ApiJson, ApiResult};

/// How often cards that wait too long for triage are looked for.
const STUCK_EVERY: Duration = Duration::from_secs(30);

/// Tells people of cards that wait too long for triage, with or without the
/// workflow engine, reminds them of unanswered removal requests and carries out
/// chosen removals whose runs have ended. It writes events, so the caller
/// aborts it before the store closes.
pub(crate) fn spawn_stuck(store: Store) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut every = tokio::time::interval(STUCK_EVERY);
        loop {
            every.tick().await;
            let told = store
                .write_background(|tx| triage::notify_stuck(tx, now_millis()))
                .await;
            match told {
                Ok(_) => {}
                Err(StoreError::Closed) => return,
                Err(err) => {
                    tracing::warn!(error = %err, "could not look for cards stuck before triage");
                }
            }
            let swept = store
                .write_background(|tx| removal::sweep(tx, now_millis()))
                .await;
            match swept {
                Ok(_) => {}
                Err(StoreError::Closed) => return,
                Err(err) => {
                    tracing::warn!(error = %err, "could not look at open removal requests");
                }
            }
        }
    })
}

/// `{"unread": n, "notifications": [...]}`, newest first.
pub(crate) async fn list(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Response> {
    let user = principal.user_id;
    let (unread, list) = store
        .read(move |c| {
            Ok((
                notifications::unread_count(c, user)?,
                notifications::list(c, user)?,
            ))
        })
        .await?;
    Ok(Json(json!({ "unread": unread, "notifications": list })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadBody {
    /// The newest notification the person has seen.
    up_to: i64,
}

/// Marks the caller's notifications up to `up_to` as read.
pub(crate) async fn mark_read(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    ApiJson(body): ApiJson<ReadBody>,
) -> ApiResult<Response> {
    let user = principal.user_id;
    idem::json(&store, StatusCode::OK, move |tx| {
        let marked = notifications::mark_read(tx, now_millis(), user, body.up_to)?;
        Ok(json!({ "marked": marked }))
    })
    .await
}
