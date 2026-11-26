//! A person's own notifications over the API.

use aurora_store::auth::Principal;
use aurora_store::{Store, notifications, now_millis};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;

use crate::idem;
use crate::routes::{ApiJson, ApiResult};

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
