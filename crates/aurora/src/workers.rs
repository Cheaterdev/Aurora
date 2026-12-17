//! The remote worker routes: the owner makes a pairing code and revokes a
//! worker; the worker program pairs with the code. The rules live in
//! `aurora_store::workers`.
//!
//! `POST /worker/pair` is public: the code is the credential. Wrong codes
//! count against the client address like failed sign-ins, so a code cannot
//! be guessed in its ten minutes. The answer carries the worker key once; a
//! repeat with the same request id is answered without it.

use aurora_store::auth::Principal;
use aurora_store::workers::{self, PairRequest, Worker};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::auth::no_store;
use crate::idem;
use crate::routes::{ApiError, ApiResult};
use crate::shield::Guard;

/// The sign-in counter name that pairing failures are counted under, with the
/// address: one client guessing codes cannot lock pairing for everyone.
fn pairing_counter(guard: &Guard) -> String {
    format!("\u{0}worker-pairing {}", guard.ip)
}

fn owner_only(principal: &Principal) -> ApiResult<()> {
    if principal.is_owner() {
        Ok(())
    } else {
        Err(StoreError::from(Rejection::Forbidden(
            "only the owner can manage workers".into(),
        ))
        .into())
    }
}

/// `GET /workers`: every worker, revoked ones included. Owner only.
pub(crate) async fn list(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Json<Vec<Worker>>> {
    owner_only(&principal)?;
    Ok(Json(store.read(workers::list_workers).await?))
}

#[derive(Serialize)]
struct PairingCode {
    /// Shown once; only its hash is kept.
    code: String,
    /// Unix milliseconds.
    expires: i64,
}

/// `POST /workers/pairing-codes`: a one-time code for `aurora-worker pair`.
pub(crate) async fn create_pairing_code(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Response> {
    idem::secret(&store, StatusCode::CREATED, move |tx| {
        let made = workers::create_pairing_code(tx, now_millis(), &principal)?;
        Ok(PairingCode {
            code: made.code,
            expires: made.expires,
        })
    })
    .await
    .map(no_store)
}

/// `POST /workers/{id}/revoke`: the worker's key stops working at once.
/// Answers `204` like revoking a key: the worker carries its key's prefix,
/// and nothing key-shaped is kept in the request log.
pub(crate) async fn revoke(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        workers::revoke(tx, now_millis(), &principal, id).map(drop)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairBody {
    code: String,
    /// The machine name.
    name: String,
    #[serde(default)]
    version: String,
}

impl std::fmt::Debug for PairBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairBody")
            .field("code", &"[redacted]")
            .field("name", &self.name)
            .field("version", &self.version)
            .finish()
    }
}

/// `POST /worker/pair`, public: uses the code and answers with the worker,
/// its key (once) and its settings.
pub(crate) async fn pair(
    State(store): State<Store>,
    guard: Guard,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let counter = pairing_counter(&guard);
    guard
        .shield
        .check_sign_in(guard.ip, &counter)
        .map_err(|wait| {
            ApiError::throttled("too many wrong pairing codes; try again later", wait)
        })?;
    let target = uri
        .path_and_query()
        .map(ToString::to_string)
        .unwrap_or_default();
    let key = idem::public_request_key(&headers, &method, &target, &body)?;
    let parsed: PairBody = serde_json::from_slice(&body).map_err(|err| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid JSON body: {err}"),
        )
    })?;
    let address = guard.ip.to_string();
    let answer = idem::secret_keyed(&store, key, StatusCode::CREATED, move |tx| {
        workers::pair(
            tx,
            now_millis(),
            &PairRequest {
                code: &parsed.code,
                name: &parsed.name,
                version: &parsed.version,
                address: Some(&address),
            },
        )
    })
    .await;
    match answer {
        Ok(response) => {
            guard.shield.record_sign_in_success(&counter);
            Ok(no_store(response))
        }
        Err(err) => {
            if err.status() == StatusCode::UNAUTHORIZED {
                guard.shield.record_sign_in_failure(guard.ip, &counter);
            }
            Err(err)
        }
    }
}
