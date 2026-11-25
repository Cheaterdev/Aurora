//! The listener GitHub's webhooks are sent to.
//!
//! Answers: `200` handled (or already handled, or a ping), `202` ignored
//! event, `400` malformed, `401` missing or wrong signature, `413` body over
//! 5 MiB, `503` Aurora could not be used right now (GitHub or a person can
//! redeliver; nothing is marked as handled), `500` a failure repeating will not
//! fix without a change (for example a missing permission), also not marked.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::aurora::Fail;
use crate::store::Seen;
use crate::work::{Ctx, handle};

/// The largest body accepted. GitHub itself sends at most 25 MiB; a push or
/// pull request that is bigger than this is not one a card cares about.
pub const MAX_BODY: usize = 5 * 1024 * 1024;

pub struct App {
    pub ctx: Ctx,
    /// Held while a delivery is handled, so two copies of one delivery cannot
    /// both run.
    pub seen: Mutex<Seen>,
    /// For crash tests: `before_mark` ends the process after Aurora was
    /// changed and before the delivery is recorded.
    pub failpoint: Option<String>,
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", post(receive))
        .route("/github", post(receive))
        .route("/health", get(|| async { "ok" }))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(app)
}

fn reply(status: StatusCode, text: &str) -> Response {
    (status, axum::Json(json!({ "status": text }))).into_response()
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn receive(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let signature = header_text(&headers, "x-hub-signature-256").unwrap_or_default();
    if !crate::signature::verify(app.ctx.config.webhook_secret.expose(), signature, &body) {
        tracing::warn!("refused a delivery: missing or wrong signature");
        return reply(StatusCode::UNAUTHORIZED, "invalid signature");
    }
    let event = header_text(&headers, "x-github-event").unwrap_or_default();
    if event == "ping" {
        return reply(StatusCode::OK, "pong");
    }
    let Some(delivery) = header_text(&headers, "x-github-delivery").filter(|d| !d.is_empty())
    else {
        return reply(StatusCode::BAD_REQUEST, "missing X-GitHub-Delivery");
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        tracing::warn!(delivery, event, "refused a delivery: the body is not JSON");
        return reply(StatusCode::BAD_REQUEST, "the body is not JSON");
    };

    let mut seen = app.seen.lock().await;
    if seen.contains(delivery) {
        return reply(StatusCode::OK, "duplicate delivery ignored");
    }
    match handle(&app.ctx, event, delivery, &payload).await {
        Ok(done) => {
            if app.failpoint.as_deref() == Some("before_mark") {
                std::process::exit(86);
            }
            if let Err(e) = seen.insert(delivery) {
                // Not recorded: a redelivery repeats the work, which is safe.
                tracing::error!(delivery, "{e}");
                return reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not record the delivery",
                );
            }
            tracing::info!(delivery, event, "{done}");
            reply(StatusCode::OK, &done)
        }
        Err(Fail::Retry {
            message,
            retry_after,
        }) => {
            tracing::warn!(delivery, event, "will need a redelivery: {message}");
            let mut response = reply(StatusCode::SERVICE_UNAVAILABLE, &message);
            if let Some(secs) = retry_after
                && let Ok(value) = HeaderValue::from_str(&secs.to_string())
            {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            response
        }
        Err(Fail::Fatal(message)) => {
            tracing::error!(delivery, event, "failed: {message}");
            reply(StatusCode::INTERNAL_SERVER_ERROR, &message)
        }
    }
}
