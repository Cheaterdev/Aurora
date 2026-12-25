//! The webhooks of a project in its settings window: the list with an on/off
//! switch each, one webhook with its form, the workflows that use it, a new
//! secret and its delivery log with every try, and the form that makes a new
//! one.
//!
//! The forms are plain HTML posts that go through the same store functions as
//! the REST API (so the same permission checks and events) and answer with a
//! redirect. A refused form comes back as the view again with the reason and
//! the text the person typed. Every form carries a request id, so sending it
//! twice changes nothing the second time. The signing secret of a new webhook
//! is shown once, in the answer to the form that made it, and nowhere else.
//! Members see the webhooks and the log; the forms are the owner's.

use std::collections::HashMap;
use std::sync::Arc;

use aurora_store::auth::Principal;
use aurora_store::projects;
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::webhooks::{
    self, DeliveryDetail, NewWebhook, UrlPolicy, Webhook, WebhookPatch, WorkflowUse,
};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::{PageResult, project_settings};
use crate::routes::ApiError;

/// Deliveries shown on one page of the log.
const LOG_PAGE: i64 = 25;

/// The text in the form: what a person typed that was refused, or what is saved.
#[derive(Clone)]
pub struct Draft {
    pub name: String,
    pub url: String,
    pub kinds: String,
    pub enabled: bool,
}

/// The log of one webhook.
pub struct Log {
    pub hook: Webhook,
    pub deliveries: Vec<DeliveryDetail>,
    /// The `before` this page of the log was asked with.
    pub before: Option<i64>,
    /// The delivery id to pass as `before` for the next older page.
    pub older: Option<i64>,
}

/// Which part of the webhooks is shown.
pub enum Part {
    List,
    New,
    One(Box<Log>),
}

/// Which part is asked for.
#[derive(Clone, Copy)]
enum Asked {
    List,
    New,
    One { hook: i64, before: Option<i64> },
}

impl Asked {
    fn one(hook: i64) -> Asked {
        Asked::One { hook, before: None }
    }
}

/// The secret of a webhook just made or given a new one, shown once.
pub struct Fresh {
    pub name: String,
    pub secret: String,
    pub rotated: bool,
}

pub struct PageData {
    pub key: String,
    pub hooks: Vec<Webhook>,
    /// The workflows that send to each webhook, by its name in lower case.
    pub used: HashMap<String, Vec<WorkflowUse>>,
    pub part: Part,
    pub manage: bool,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    pub draft: Option<Draft>,
    pub fresh: Option<Fresh>,
    pub request_id: String,
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "saved" => "The webhook was saved.",
        "on" => "The webhook is on. It sends what happens from now on.",
        "off" => "The webhook is off.",
        "ping" => "A test delivery was queued. Its result appears in the log below.",
        "redelivery" => "The delivery was queued to be sent again.",
        "repeated" => {
            "That form was already sent. The secret is shown only once, with the first answer."
        }

        _ => return None,
    })
}

fn load(
    conn: &aurora_store::rusqlite::Connection,
    principal: &Principal,
    key: &str,
    asked: Asked,
    done: Option<&str>,
) -> Result<PageData, StoreError> {
    let project = projects::get_project(conn, key)?;
    let hooks = webhooks::list(conn, principal, key)?;
    let part = match asked {
        Asked::List => Part::List,
        Asked::New if principal.is_owner() => Part::New,
        Asked::New => return Err(Rejection::NotFound("webhook".into()).into()),
        Asked::One { hook, before } => {
            Part::One(Box::new(load_log(conn, principal, key, hook, before)?))
        }
    };
    Ok(PageData {
        key: project.key,
        hooks,
        used: webhooks::usage(conn, principal, key)?,
        part,
        manage: principal.is_owner(),
        now: now_millis(),
        notice: notice_text(done),
        error: None,
        draft: None,
        fresh: None,
        request_id: fresh_request_id(),
    })
}

fn load_log(
    conn: &aurora_store::rusqlite::Connection,
    principal: &Principal,
    key: &str,
    id: i64,
    before: Option<i64>,
) -> Result<Log, StoreError> {
    let hook = webhooks::get(conn, principal, key, id)?;
    let mut list =
        webhooks::list_deliveries(conn, principal, key, id, None, before, Some(LOG_PAGE + 1))?;
    let older = if i64::try_from(list.len()).unwrap_or(0) > LOG_PAGE {
        list.truncate(usize::try_from(LOG_PAGE).unwrap_or(25));
        list.last().map(|d| d.id)
    } else {
        None
    };
    let deliveries = list
        .iter()
        .map(|d| webhooks::get_delivery(conn, principal, key, id, d.id))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Log {
        hook,
        deliveries,
        before,
        older,
    })
}

/// The answer: the window with the webhooks in it.
async fn draw(
    store: &Store,
    principal: Principal,
    key: String,
    headers: &HeaderMap,
    status: StatusCode,
    data: PageData,
) -> Result<Response, StoreError> {
    let shown = super::webhooks_view::shown(&data);
    let at = key.clone();
    let window = store
        .read(move |conn| project_settings::window(conn, &principal, &at, &shown))
        .await?;
    project_settings::respond(store, principal, key, headers, status, window).await
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
    hook: Option<i64>,
    before: Option<i64>,
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let asked = match query.hook {
        Some(hook) => Asked::One {
            hook,
            before: query.before,
        },
        None => Asked::List,
    };
    let at = key.clone();
    let data = store
        .read(move |c| load(c, &principal, &at, asked, query.done.as_deref()))
        .await?;
    Ok(draw(&store, principal, key, &headers, StatusCode::OK, data).await?)
}

/// `GET /p/{key}/settings/webhooks/new`.
pub(super) async fn new_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> PageResult {
    let at = key.clone();
    let data = store
        .read(move |c| load(c, &principal, &at, Asked::New, None))
        .await?;
    Ok(draw(&store, principal, key, &headers, StatusCode::OK, data).await?)
}

/// The address the page had before it became part of the project's settings.
pub(super) async fn moved(Path(key): Path<String>, RawQuery(query): RawQuery) -> Redirect {
    let query = query.map(|query| format!("?{query}")).unwrap_or_default();
    Redirect::to(&format!("/p/{key}/settings/webhooks{query}"))
}

fn back(key: &str, hook: Option<i64>, done: &str) -> Response {
    let target = match hook {
        Some(id) => format!("/p/{key}/settings/webhooks?hook={id}&done={done}"),
        None => format!("/p/{key}/settings/webhooks?done={done}"),
    };
    Redirect::to(&target).into_response()
}

/// The view again, with the reason and what the person typed.
async fn refused(
    store: &Store,
    principal: Principal,
    key: String,
    headers: &HeaderMap,
    asked: Asked,
    err: ApiError,
    draft: Option<Draft>,
) -> Result<Response, ApiError> {
    // Only an owner has the form; for anyone else the refusal is the answer.
    if !principal.is_owner() {
        return Err(err);
    }
    let status = err.status();
    let message = err.message().to_string();
    let at = key.clone();
    let mut data = store
        .read(move |c| load(c, &principal, &at, asked, None))
        .await?;
    data.error = Some(message);
    data.draft = draft;
    Ok(draw(store, principal, key, headers, status, data).await?)
}

/// The view with a secret that is shown this once.
async fn with_secret(
    store: &Store,
    principal: Principal,
    key: String,
    headers: &HeaderMap,
    asked: Asked,
    fresh: Fresh,
) -> Result<Response, ApiError> {
    let at = key.clone();
    let mut data = store
        .read(move |c| load(c, &principal, &at, asked, None))
        .await?;
    data.fresh = Some(fresh);
    Ok(draw(store, principal, key, headers, StatusCode::OK, data).await?)
}

/// The kinds a person typed: separated by lines, commas or spaces.
fn parse_kinds(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

#[derive(Deserialize)]
pub(super) struct HookForm {
    name: String,
    url: String,
    kinds: String,
    enabled: Option<String>,
    request_id: Option<String>,
}

pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(policy): Extension<Arc<UrlPolicy>>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Form(form): Form<HookForm>,
) -> Result<Response, ApiError> {
    let draft = Draft {
        name: form.name.clone(),
        url: form.url.clone(),
        kinds: form.kinds.clone(),
        enabled: form.enabled.is_some(),
    };
    let new = NewWebhook {
        name: form.name.trim().to_string(),
        url: form.url.trim().to_string(),
        kinds: parse_kinds(&form.kinds),
        enabled: Some(form.enabled.is_some()),
    };
    let fingerprint = serde_json::json!([
        "create-webhook",
        key,
        new.name,
        new.url,
        new.kinds,
        new.enabled
    ])
    .to_string();
    let request = match form.request_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => Some(
            RequestKey::new(principal.user_id, id, &[fingerprint.as_bytes()])
                .map_err(|rejection| ApiError::from(StoreError::from(rejection)))?,
        ),
        None => None,
    };
    let by = principal;
    let at = key.clone();
    let now = now_millis();
    let retention = store.request_retention();
    let result = store
        .write(move |tx| {
            request_log::run(tx, request.as_ref(), now, retention, || {
                let made = webhooks::create(tx, now, &by, &at, new, &policy)?;
                // The secret is the reply, which is not stored; a repeat finds
                // an empty one.
                Ok(Reply {
                    status: 200,
                    body: made.secret,
                    stored_body: Some(String::new()),
                    keep: false,
                })
            })
        })
        .await;
    match result {
        Ok(Run::Fresh(reply)) => {
            let fresh = Fresh {
                name: draft.name.trim().to_string(),
                secret: reply.body,
                rotated: false,
            };
            with_secret(&store, principal, key, &headers, Asked::List, fresh).await
        }
        Ok(Run::Replayed(_)) => Ok(back(&key, None, "repeated")),
        Err(err) => {
            let err = ApiError::from(err);
            refused(
                &store,
                principal,
                key,
                &headers,
                Asked::New,
                err,
                Some(draft),
            )
            .await
        }
    }
}

#[derive(Deserialize)]
pub(super) struct SaveForm {
    name: String,
    url: String,
    kinds: String,
    request_id: Option<String>,
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(policy): Extension<Arc<UrlPolicy>>,
    headers: HeaderMap,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<SaveForm>,
) -> Result<Response, ApiError> {
    let draft = Draft {
        name: form.name.clone(),
        url: form.url.clone(),
        kinds: form.kinds.clone(),
        enabled: true,
    };
    let patch = WebhookPatch {
        name: Some(form.name.trim().to_string()),
        url: Some(form.url.trim().to_string()),
        kinds: Some(parse_kinds(&form.kinds)),
    };
    let fingerprint = serde_json::json!([key, id, patch.name, patch.url, patch.kinds]).to_string();
    let by = principal;
    let at = key.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[b"save-webhook", fingerprint.as_bytes()],
        move |tx| webhooks::update(tx, now_millis(), &by, &at, id, patch, &policy).map(|_| ()),
    )
    .await;
    match result {
        Ok(()) => Ok(back(&key, Some(id), "saved")),
        Err(err) => {
            let asked = Asked::one(id);
            refused(&store, principal, key, &headers, asked, err, Some(draft)).await
        }
    }
}

#[derive(Deserialize)]
pub(super) struct ToggleForm {
    enabled: String,
    request_id: Option<String>,
}

pub(super) async fn toggle(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<ToggleForm>,
) -> Result<Response, ApiError> {
    let enabled = form.enabled == "yes";
    let by = principal;
    let at = key.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"toggle-webhook",
            key.as_bytes(),
            id.to_string().as_bytes(),
            if enabled { b"on" } else { b"off" },
        ],
        move |tx| webhooks::set_enabled(tx, now_millis(), &by, &at, id, enabled).map(|_| ()),
    )
    .await;
    match result {
        Ok(()) => Ok(back(&key, None, if enabled { "on" } else { "off" })),
        Err(err) => refused(&store, principal, key, &headers, Asked::List, err, None).await,
    }
}

#[derive(Deserialize)]
pub(super) struct PlainForm {
    request_id: Option<String>,
}

/// Gives a webhook a new secret and shows it, once, in the answer.
pub(super) async fn rotate(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    let fingerprint = serde_json::json!(["rotate-webhook", key, id]).to_string();
    let request = match form.request_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => Some(
            RequestKey::new(principal.user_id, id, &[fingerprint.as_bytes()])
                .map_err(|rejection| ApiError::from(StoreError::from(rejection)))?,
        ),
        None => None,
    };
    let by = principal;
    let at = key.clone();
    let now = now_millis();
    let retention = store.request_retention();
    let result = store
        .write(move |tx| {
            request_log::run(tx, request.as_ref(), now, retention, || {
                let made = webhooks::rotate_secret(tx, now, &by, &at, id)?;
                // As for a new webhook, the secret is never stored as a reply.
                Ok(Reply {
                    status: 200,
                    body: made.secret,
                    stored_body: Some(String::new()),
                    keep: false,
                })
            })
        })
        .await;
    let asked = Asked::one(id);
    match result {
        Ok(Run::Fresh(reply)) => {
            let at = key.clone();
            let hook = store
                .read(move |c| webhooks::get(c, &principal, &at, id))
                .await?;
            let fresh = Fresh {
                name: hook.name,
                secret: reply.body,
                rotated: true,
            };
            with_secret(&store, principal, key, &headers, asked, fresh).await
        }
        Ok(Run::Replayed(_)) => Ok(back(&key, Some(id), "repeated")),
        Err(err) => {
            let err = ApiError::from(err);
            refused(&store, principal, key, &headers, asked, err, None).await
        }
    }
}

pub(super) async fn ping(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    let by = principal;
    let at = key.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[b"ping-webhook", key.as_bytes(), id.to_string().as_bytes()],
        move |tx| webhooks::ping(tx, now_millis(), &by, &at, id).map(|_| ()),
    )
    .await;
    match result {
        Ok(()) => Ok(back(&key, Some(id), "ping")),
        Err(err) => refused(&store, principal, key, &headers, Asked::one(id), err, None).await,
    }
}

pub(super) async fn redeliver(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Path((key, id, delivery)): Path<(String, i64, i64)>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    let by = principal;
    let at = key.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"redeliver",
            key.as_bytes(),
            id.to_string().as_bytes(),
            delivery.to_string().as_bytes(),
        ],
        move |tx| webhooks::redeliver(tx, now_millis(), &by, &at, id, delivery).map(|_| ()),
    )
    .await;
    match result {
        Ok(()) => Ok(back(&key, Some(id), "redelivery")),
        Err(err) => refused(&store, principal, key, &headers, Asked::one(id), err, None).await,
    }
}
