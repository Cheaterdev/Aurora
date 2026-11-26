//! Confirming or rejecting a waiting workflow link, and dismissing the marker
//! of a limit stop, from the issue page. Plain forms, so they work without the
//! script.

use aurora_store::auth::Principal;
use aurora_store::{Store, now_millis, workflow_engine};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::apply;
use crate::routes::ApiError;

#[derive(Deserialize)]
pub(super) struct DecisionForm {
    request_id: Option<String>,
}

pub(super) async fn confirm(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<DecisionForm>,
) -> Result<Response, ApiError> {
    decide(&store, principal, key, number, id, form, true).await
}

pub(super) async fn reject(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<DecisionForm>,
) -> Result<Response, ApiError> {
    decide(&store, principal, key, number, id, form, false).await
}

pub(super) async fn dismiss(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<DecisionForm>,
) -> Result<Response, ApiError> {
    let project = key.clone();
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[b"dismiss-marker", key.as_bytes(), id.to_string().as_bytes()],
        move |tx| workflow_engine::dismiss(tx, now_millis(), &principal, &project, id).map(|_| ()),
    )
    .await;
    // Already gone: the page says so.
    let done = match result {
        Ok(()) => "dismissed",
        Err(err) if err.status() == axum::http::StatusCode::CONFLICT => "unmarked",
        Err(err) => return Err(err),
    };
    Ok(Redirect::to(&format!("/p/{key}/{number}?link={done}#workflow-limits")).into_response())
}

async fn decide(
    store: &Store,
    principal: Principal,
    key: String,
    number: i64,
    id: i64,
    form: DecisionForm,
    yes: bool,
) -> Result<Response, ApiError> {
    let (word, done): (&[u8], _) = if yes {
        (b"confirm-link", "confirmed")
    } else {
        (b"reject-link", "rejected")
    };
    let project = key.clone();
    let result = apply(
        store,
        &principal,
        form.request_id.as_deref(),
        &[word, key.as_bytes(), id.to_string().as_bytes()],
        move |tx| {
            let answer = if yes {
                workflow_engine::confirm
            } else {
                workflow_engine::reject
            };
            answer(tx, now_millis(), &principal, &project, id).map(|_| ())
        },
    )
    .await;
    // A question answered or withdrawn meanwhile: the page says so.
    let done = match result {
        Ok(()) => done,
        Err(err) if err.status() == axum::http::StatusCode::CONFLICT => "gone",
        Err(err) => return Err(err),
    };
    Ok(Redirect::to(&format!(
        "/p/{key}/{number}?link={done}#workflow-confirmations"
    ))
    .into_response())
}
