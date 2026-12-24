//! The webhooks tab of a project's settings: the webhooks with their on/off
//! switch, the workflows that use them, Ping, a new secret and an edit form,
//! the delivery log of one of them with every try and a Redeliver button, and
//! the form that makes a new one.
//!
//! The forms are plain HTML posts that go through the same store functions as
//! the REST API (so the same permission checks and events) and answer with a
//! redirect. A refused form comes back as the page again with the reason and
//! the text the person typed. Every form carries a request id, so sending it
//! twice changes nothing the second time. The signing secret of a new webhook
//! is shown once, in the answer to the form that made it, and nowhere else.
//! Members see the page and the log; the forms are the owner's.

use std::collections::HashMap;
use std::sync::Arc;

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::projects::{self, Project};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::webhooks::{
    self, DeliveryDetail, NewWebhook, UrlPolicy, Webhook, WebhookPatch, WorkflowUse,
};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, Query, RawQuery, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::{PageResult, html_response, no_store, ok};
use crate::routes::ApiError;

/// Deliveries shown on one page of the log.
const LOG_PAGE: i64 = 25;

/// Text a person typed that is shown again after a refusal; `hook` is the
/// webhook it was meant for, `None` for a new one.
#[derive(Clone)]
pub struct Draft {
    pub hook: Option<i64>,
    pub name: String,
    pub url: String,
    pub kinds: String,
    pub enabled: bool,
}

/// The log of one webhook.
pub struct Log {
    pub hook: Webhook,
    pub deliveries: Vec<DeliveryDetail>,
    /// The delivery id to pass as `before` for the next older page.
    pub older: Option<i64>,
}

/// The secret of a webhook just made or given a new one, shown once.
pub struct Fresh {
    pub name: String,
    pub secret: String,
    pub rotated: bool,
}

pub struct PageData {
    pub user: User,
    pub project: Project,
    pub hooks: Vec<Webhook>,
    /// The workflows that send to each webhook, by its name in lower case.
    pub used: HashMap<String, Vec<WorkflowUse>>,
    pub log: Option<Log>,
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
        "ping" => "A test delivery was queued. It shows in the log in a moment.",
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
    hook: Option<i64>,
    before: Option<i64>,
    done: Option<&str>,
) -> Result<PageData, StoreError> {
    let project = projects::get_project(conn, key)?;
    let hooks = webhooks::list(conn, principal, key)?;
    let log = match hook {
        Some(id) => Some(load_log(conn, principal, key, id, before)?),
        None => None,
    };
    Ok(PageData {
        user: store_auth::get_user(conn, principal.user_id)?,
        project,
        hooks,
        used: webhooks::usage(conn, principal, key)?,
        log,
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
        older,
    })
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
    Path(key): Path<String>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let data = store
        .read(move |c| {
            load(
                c,
                &principal,
                &key,
                query.hook,
                query.before,
                query.done.as_deref(),
            )
        })
        .await?;
    Ok(no_store(ok(super::webhooks_view::page(&data))))
}

/// The address the page had before it became a tab of the project's settings.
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

/// The page again, with the reason and what the person typed.
async fn refused(
    store: &Store,
    principal: Principal,
    key: String,
    hook: Option<i64>,
    err: ApiError,
    draft: Option<Draft>,
) -> Result<Response, ApiError> {
    let status = err.status();
    let message = err.message().to_string();
    let mut data = store
        .read(move |c| load(c, &principal, &key, hook, None, None))
        .await?;
    data.error = Some(message);
    data.draft = draft;
    Ok(html_response(status, super::webhooks_view::page(&data)))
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
    Path(key): Path<String>,
    Form(form): Form<HookForm>,
) -> Result<Response, ApiError> {
    let draft = Draft {
        hook: None,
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
            let name = draft.name.trim().to_string();
            let mut data = store
                .read(move |c| load(c, &principal, &key, None, None, None))
                .await?;
            data.fresh = Some(Fresh {
                name,
                secret: reply.body,
                rotated: false,
            });
            Ok(no_store(ok(super::webhooks_view::page(&data))))
        }
        Ok(Run::Replayed(_)) => Ok(back(&key, None, "repeated")),
        Err(err) => {
            refused(
                &store,
                principal,
                key,
                None,
                ApiError::from(err),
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
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<SaveForm>,
) -> Result<Response, ApiError> {
    let draft = Draft {
        hook: Some(id),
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
        Ok(()) => Ok(back(&key, None, "saved")),
        Err(err) => refused(&store, principal, key, None, err, Some(draft)).await,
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
        Err(err) => refused(&store, principal, key, None, err, None).await,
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
    match result {
        Ok(Run::Fresh(reply)) => {
            let mut data = store
                .read(move |c| load(c, &principal, &key, None, None, None))
                .await?;
            let name = data.hooks.iter().find(|hook| hook.id == id);
            data.fresh = Some(Fresh {
                name: name.map(|hook| hook.name.clone()).unwrap_or_default(),
                secret: reply.body,
                rotated: true,
            });
            Ok(no_store(ok(super::webhooks_view::page(&data))))
        }
        Ok(Run::Replayed(_)) => Ok(back(&key, None, "repeated")),
        Err(err) => refused(&store, principal, key, None, ApiError::from(err), None).await,
    }
}

pub(super) async fn ping(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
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
        Err(err) => refused(&store, principal, key, Some(id), err, None).await,
    }
}

pub(super) async fn redeliver(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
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
        Err(err) => refused(&store, principal, key, Some(id), err, None).await,
    }
}
