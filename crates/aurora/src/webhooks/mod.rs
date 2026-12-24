//! Webhooks over HTTP, and the background task that delivers them. The rules,
//! the consumer step, the retry decisions and the delivery log live in
//! `aurora_store::webhooks`; this module maps them to routes, makes the HTTP
//! requests ([`send`]) and signs them ([`signing`]).
//!
//! One task does both jobs: it turns new events into delivery rows, then hands
//! the due rows to at most `max_in_flight` sender tasks. Everything a sender
//! learns is written back in one transaction per try, so a crash loses at most
//! the try that was in flight, and that one is claimed again when its lease
//! ends (the receiver may then see it twice).

pub mod send;
pub mod signing;

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::webhooks::{
    self, Due, NewWebhook, Retry, Tried, TryOutcome, UrlPolicy, WebhookPatch,
};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::auth::no_store;
use crate::config::Config;
use crate::idem;
use crate::routes::{ApiJson, ApiQuery, ApiResult};

use send::{Client, Outgoing};

/// How long the task sleeps when there is nothing to do.
const IDLE: Duration = Duration::from_millis(250);
/// Extra time a claimed delivery is held back beyond the request timeout, so
/// a try that is only slow is not started a second time.
const LEASE_SLACK: Duration = Duration::from_secs(30);

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_IN_FLIGHT: usize = 4;

/// How the delivery task behaves; built from the command line in
/// [`Settings::from_config`], by tests directly.
#[derive(Clone)]
pub struct Settings {
    pub client: Client,
    pub retry: Retry,
    pub max_in_flight: usize,
}

impl Settings {
    pub fn new(policy: UrlPolicy) -> Settings {
        Settings {
            client: Client {
                policy,
                timeout: DEFAULT_TIMEOUT,
                resolver: send::system_resolver(),
            },
            retry: Retry::default(),
            max_in_flight: DEFAULT_IN_FLIGHT,
        }
    }

    pub fn from_config(config: &Config) -> Settings {
        let web = &config.webhooks;
        let mut settings = Settings::new(web.url_policy());
        if let Some(timeout) = web.timeout {
            settings.client.timeout = timeout;
        }
        if let Some(n) = web.max_in_flight {
            settings.max_in_flight = n;
        }
        if let Some(n) = web.max_attempts {
            settings.retry.max_attempts = n;
        }
        if let Some(age) = web.max_age {
            settings.retry.max_age_ms = i64::try_from(age.as_millis()).unwrap_or(i64::MAX);
        }
        if let Some(n) = web.disable_after {
            settings.retry.disable_after = n;
        }
        if let Some(delays) = &web.retry_delays_ms {
            settings.retry.delays_ms.clone_from(delays);
        }
        settings
    }

    fn lease_ms(&self) -> i64 {
        i64::try_from((self.client.timeout + LEASE_SLACK).as_millis()).unwrap_or(i64::MAX)
    }
}

/// Starts the task. It writes events (a webhook that switches itself off), so
/// the caller aborts it before the store closes; an aborted pass loses nothing.
pub async fn spawn(store: Store, settings: Settings) -> Result<JoinHandle<()>, StoreError> {
    let slots = Arc::new(Semaphore::new(settings.max_in_flight.max(1)));
    Ok(tokio::spawn(async move {
        let mut failing = false;
        loop {
            match pass(&store, &settings, &slots).await {
                Ok(busy) => {
                    failing = false;
                    if busy {
                        continue;
                    }
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    if !failing {
                        tracing::warn!(error = %err, "webhooks could not run a pass; retrying");
                    }
                    failing = true;
                }
            }
            tokio::time::sleep(IDLE).await;
        }
    }))
}

/// One round: turn events into delivery rows, then start what is due. Returns
/// whether it did anything that may have more to follow.
async fn pass(
    store: &Store,
    settings: &Settings,
    slots: &Arc<Semaphore>,
) -> Result<bool, StoreError> {
    let stepped = store
        .write_background(|tx| webhooks::step(tx, now_millis()))
        .await?;
    let free = slots.available_permits();
    let mut started = false;
    if free > 0 {
        let lease = settings.lease_ms();
        let max_age = settings.retry.max_age_ms;
        let limit = i64::try_from(free).unwrap_or(i64::MAX);
        let due = store
            .write_background(move |tx| {
                webhooks::claim_due(tx, now_millis(), limit, lease, max_age)
            })
            .await?;
        for item in due {
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                // More were claimed than slots are free: the lease returns it.
                break;
            };
            started = true;
            let store = store.clone();
            let settings = settings.clone();
            tokio::spawn(async move {
                deliver(store, settings, item).await;
                drop(permit);
            });
        }
    }
    Ok(stepped || (started && free > 1))
}

fn jitter(seed: i64) -> f64 {
    let bits = RandomState::new().hash_one(seed);
    (bits as f64 / u64::MAX as f64) * 2.0 - 1.0
}

/// Makes one try for `due` and records how it went.
async fn deliver(store: Store, settings: Settings, due: Due) {
    let event_id = due.event_id;
    let body = store
        .read(move |conn| webhooks::body_for(conn, event_id))
        .await;
    let tried = match body {
        Ok(Some(body)) => {
            let out = Outgoing {
                url: &due.url,
                event_kind: &due.kind,
                delivery_id: due.delivery_id,
                secret: &due.secret,
                body: &body,
                timestamp: now_millis() / 1000,
            };
            settings.client.send(&out).await
        }
        Ok(None) => Tried {
            outcome: TryOutcome::Failed,
            status: None,
            duration_ms: 0,
            response: String::new(),
            error: "the event no longer exists".into(),
            permanent: true,
        },
        Err(StoreError::Closed) => return,
        Err(err) => Tried {
            outcome: TryOutcome::Failed,
            status: None,
            duration_ms: 0,
            response: String::new(),
            error: format!("could not read the event: {err}"),
            permanent: false,
        },
    };
    let retry = settings.retry.clone();
    let delivery = due.delivery_id;
    let moved = jitter(delivery);
    let settled = store
        .write_background(move |tx| {
            webhooks::record_attempt(tx, now_millis(), delivery, &tried, &retry, moved)
        })
        .await;
    match settled {
        Ok(settled) if settled.auto_disabled => {
            tracing::warn!(
                webhook = due.webhook_id,
                "a webhook was switched off after repeated failed deliveries"
            );
        }
        Ok(_) | Err(StoreError::Closed) => {}
        // The delivery stays leased and is claimed again when the lease ends.
        Err(err) => {
            tracing::warn!(webhook = due.webhook_id, error = %err, "could not record a delivery try");
        }
    }
}

// ---- routes ----

pub(crate) async fn list(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| webhooks::list(c, &principal, &key))
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(policy): Extension<Arc<UrlPolicy>>,
    Path(key): Path<String>,
    ApiJson(new): ApiJson<NewWebhook>,
) -> ApiResult<Response> {
    idem::secret(&store, StatusCode::CREATED, move |tx| {
        webhooks::create(tx, now_millis(), &principal, &key, new, &policy)
    })
    .await
    .map(no_store)
}

pub(crate) async fn get(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let hook = store
        .read(move |c| webhooks::get(c, &principal, &key, id))
        .await?;
    Ok(Json(hook).into_response())
}

pub(crate) async fn update(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(policy): Extension<Arc<UrlPolicy>>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(patch): ApiJson<WebhookPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        webhooks::update(tx, now_millis(), &principal, &key, id, patch, &policy)
    })
    .await
}

#[derive(Deserialize)]
pub(crate) struct DeleteQuery {
    #[serde(default)]
    force: bool,
}

pub(crate) async fn delete(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<DeleteQuery>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        if query.force {
            webhooks::delete_used(tx, now_millis(), &principal, &key, id)
        } else {
            webhooks::delete(tx, now_millis(), &principal, &key, id)
        }
    })
    .await
}

pub(crate) async fn enable(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        webhooks::set_enabled(tx, now_millis(), &principal, &key, id, true)
    })
    .await
}

pub(crate) async fn disable(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        webhooks::set_enabled(tx, now_millis(), &principal, &key, id, false)
    })
    .await
}

pub(crate) async fn rotate_secret(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::secret(&store, StatusCode::OK, move |tx| {
        webhooks::rotate_secret(tx, now_millis(), &principal, &key, id)
    })
    .await
    .map(no_store)
}

pub(crate) async fn ping(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::ACCEPTED, move |tx| {
        webhooks::ping(tx, now_millis(), &principal, &key, id)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveryQuery {
    state: Option<String>,
    before: Option<i64>,
    limit: Option<i64>,
}

pub(crate) async fn list_deliveries(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<DeliveryQuery>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| {
            webhooks::list_deliveries(
                c,
                &principal,
                &key,
                id,
                query.state.as_deref(),
                query.before,
                query.limit,
            )
        })
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn get_delivery(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id, delivery)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    let detail = store
        .read(move |c| webhooks::get_delivery(c, &principal, &key, id, delivery))
        .await?;
    Ok(Json(detail).into_response())
}

pub(crate) async fn redeliver(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id, delivery)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::ACCEPTED, move |tx| {
        webhooks::redeliver(tx, now_millis(), &principal, &key, id, delivery)
    })
    .await
}
