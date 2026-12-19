//! The API keys tab of Settings: keys with their create, rotate and revoke forms and, for
//! the owner, the form that makes an agent user. The owner sees every person's
//! and agent's keys, a member only their own; agent users have no page at all.
//!
//! The secret of a new or rotated key is in the answer to the form that made it
//! and nowhere else: it is not in any address, and the request log keeps an
//! empty body, so a repeated form can only say that the key was shown once.

use aurora_store::auth::{self as store_auth, ApiKey, NewKey, Principal, Role, Scope, User};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::{PageResult, html_response, ok};
use crate::routes::ApiError;

/// A user and the keys the viewer may manage.
pub struct Holder {
    pub user: User,
    pub keys: Vec<ApiKey>,
}

/// A key just made or rotated, with the server address to connect to.
pub struct Fresh {
    pub name: String,
    pub secret: String,
    pub address: String,
}

pub struct PageData {
    pub user: User,
    /// The viewer first.
    pub holders: Vec<Holder>,
    pub owner: bool,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    pub fresh: Option<Fresh>,
    pub request_id: String,
}

fn people_only(principal: &Principal) -> Result<(), StoreError> {
    if principal.role == Role::Agent {
        return Err(Rejection::Forbidden("this page is for people".into()).into());
    }
    Ok(())
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "agent" => "The agent user was created. Create a key for it below.",
        "revoked" => "The key was revoked.",
        "repeated" => {
            "That form was already sent. A key is shown only once, with the first answer. \
             If you did not copy it, rotate the key."
        }
        _ => return None,
    })
}

fn load(
    conn: &Connection,
    principal: &Principal,
    done: Option<&str>,
) -> Result<PageData, StoreError> {
    people_only(principal)?;
    let user = store_auth::get_user(conn, principal.user_id)?;
    let mut users = vec![user.clone()];
    if principal.is_owner() {
        users.extend(
            store_auth::list_key_holders(conn)?
                .into_iter()
                .filter(|other| other.id != principal.user_id),
        );
    }
    let holders = users
        .into_iter()
        .map(|user| {
            let keys = store_auth::list_keys(conn, principal, user.id)?;
            Ok(Holder { user, keys })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(PageData {
        user,
        holders,
        owner: principal.is_owner(),
        now: now_millis(),
        notice: notice_text(done),
        error: None,
        fresh: None,
        request_id: fresh_request_id(),
    })
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
}

/// `GET /keys`: the page moved into Settings; the notice code goes along.
pub(super) async fn moved(Query(query): Query<PageQuery>) -> Response {
    match query
        .done
        .as_deref()
        .filter(|code| notice_text(Some(code)).is_some())
    {
        Some(code) => back(code),
        None => Redirect::to(PAGE).into_response(),
    }
}

/// `GET /settings/keys`.
pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    done: Option<String>,
) -> PageResult {
    let loaded = store
        .read(move |c| load(c, &principal, done.as_deref()))
        .await;
    match loaded {
        Ok(data) => Ok(ok(super::keys_view::page(&data))),
        Err(err @ StoreError::Rejected(Rejection::Forbidden(_))) => {
            Ok(ApiError::from(err).into_response())
        }
        Err(err) => Err(err.into()),
    }
}

/// Where the page lives; the forms keep posting to `/keys/...`.
const PAGE: &str = "/settings/keys";

fn back(done: &str) -> Response {
    Redirect::to(&format!("{PAGE}?done={done}")).into_response()
}

/// The page again with the reason.
async fn refused(store: &Store, principal: Principal, err: ApiError) -> Result<Response, ApiError> {
    let status = err.status();
    let message = err.message().to_string();
    if principal.role == Role::Agent {
        return Ok(err.into_response());
    }
    let mut data = store.read(move |c| load(c, &principal, None)).await?;
    data.error = Some(message);
    Ok(html_response(status, super::keys_view::page(&data)))
}

/// The address clients reach this server at: the configured public URL, else
/// the origin the browser sent the form from. It ends up inside a command a
/// person pastes into a shell, so only the characters of a plain address pass.
pub(super) fn server_address(store: &Store, headers: &HeaderMap) -> String {
    let plain = |text: &&str| {
        text.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/[]".contains(&b))
    };
    let public = store.public_url();
    public
        .as_deref()
        .filter(plain)
        .or_else(|| {
            headers
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok())
                .filter(plain)
        })
        .unwrap_or("http://127.0.0.1:8787")
        .trim_end_matches('/')
        .to_string()
}

/// Runs a change that makes a secret and answers with the page that shows it.
async fn reveal(
    store: &Store,
    principal: Principal,
    headers: &HeaderMap,
    request_id: &str,
    fingerprint: &[&[u8]],
    change: impl FnOnce(&Transaction<'_>) -> Result<NewKey, StoreError> + Send + 'static,
) -> Result<Response, ApiError> {
    let request = match Some(request_id).filter(|id| !id.is_empty()) {
        Some(id) => Some(
            RequestKey::new(principal.user_id, id, fingerprint)
                .map_err(|rejection| ApiError::from(StoreError::from(rejection)))?,
        ),
        None => None,
    };
    let now = now_millis();
    let retention = store.request_retention();
    // Taken out of the transaction in memory; the log is given nothing.
    let result = store
        .write(move |tx| {
            request_log::run(tx, request.as_ref(), now, retention, || {
                let made = change(tx)?;
                Ok(Reply {
                    status: 200,
                    body: serde_json::to_string(&(&made.info.name, &made.key))?,
                    stored_body: Some(String::new()),
                    keep: false,
                })
            })
        })
        .await;
    match result {
        Ok(Run::Fresh(reply)) => {
            let (name, secret): (String, String) =
                serde_json::from_str(&reply.body).map_err(StoreError::from)?;
            let mut data = store.read(move |c| load(c, &principal, None)).await?;
            data.fresh = Some(Fresh {
                name,
                secret,
                address: server_address(store, headers),
            });
            Ok(ok(super::keys_view::page(&data)))
        }
        Ok(Run::Replayed(_)) => Ok(back("repeated")),
        Err(err) => refused(store, principal, ApiError::from(err)).await,
    }
}

#[derive(Deserialize)]
pub(super) struct AgentForm {
    name: String,
    request_id: String,
}

pub(super) async fn create_agent(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<AgentForm>,
) -> Result<Response, ApiError> {
    let by = principal;
    let name = form.name.clone();
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[b"create-agent-user", form.name.as_bytes()],
        move |tx| store_auth::create_agent_user(tx, now_millis(), &by, &name).map(drop),
    )
    .await;
    match result {
        Ok(()) => Ok(back("agent")),
        Err(err) => refused(&store, principal, err).await,
    }
}

#[derive(Deserialize)]
pub(super) struct KeyForm {
    user_id: i64,
    name: String,
    scope: Scope,
    request_id: String,
}

pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<KeyForm>,
) -> Result<Response, ApiError> {
    if let Err(err) = people_only(&principal) {
        return Ok(ApiError::from(err).into_response());
    }
    let fingerprint = serde_json::json!(["create-key", form.user_id, form.name, form.scope]);
    let by = principal;
    reveal(
        &store,
        principal,
        &headers,
        &form.request_id,
        &[fingerprint.to_string().as_bytes()],
        move |tx| {
            store_auth::create_key(tx, now_millis(), &by, form.user_id, &form.name, form.scope)
        },
    )
    .await
}

#[derive(Deserialize)]
pub(super) struct PlainForm {
    request_id: String,
}

pub(super) async fn rotate(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    if let Err(err) = people_only(&principal) {
        return Ok(ApiError::from(err).into_response());
    }
    let by = principal;
    reveal(
        &store,
        principal,
        &headers,
        &form.request_id,
        &[b"rotate-key", id.to_string().as_bytes()],
        move |tx| store_auth::rotate_key(tx, now_millis(), &by, id),
    )
    .await
}

pub(super) async fn revoke(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    if let Err(err) = people_only(&principal) {
        return Ok(ApiError::from(err).into_response());
    }
    let by = principal;
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[b"revoke-key", id.to_string().as_bytes()],
        move |tx| store_auth::revoke_key(tx, now_millis(), &by, id).map(drop),
    )
    .await;
    match result {
        Ok(()) => Ok(back("revoked")),
        Err(err) => refused(&store, principal, err).await,
    }
}
