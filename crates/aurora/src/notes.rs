//! REST handlers for a project's pinned coordinator notes. The rules live in
//! `aurora_store::notes`; the notes text itself is a normal document and is
//! read through the document routes with their permission checks.

use aurora_store::auth::Principal;
use aurora_store::notes;
use aurora_store::{Store, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::idem;
use crate::routes::{ApiJson, ApiResult};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinBody {
    document_id: i64,
}

/// `{"project": "DEMO", "pinned": null | {document_id, title, chars, revision, updated}}`.
pub(crate) async fn get_notes(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let info = store.read(move |c| notes::info(c, &key)).await?;
    Ok(Json(info).into_response())
}

/// Pins a document of the project as its coordinator notes. Owners only.
pub(crate) async fn put_notes(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<PinBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        notes::pin(tx, now_millis(), &actor, &key, body.document_id)
    })
    .await
}

/// Removes the pin. Owners only.
pub(crate) async fn delete_notes(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        notes::unpin(tx, now_millis(), &actor, &key)
    })
    .await
}
