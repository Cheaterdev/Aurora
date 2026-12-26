//! What the server-rendered forms share: a change that happens once per request
//! id, and the text a browser form sends.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use aurora_store::auth::Principal;
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::rusqlite::Transaction;
use aurora_store::{Store, StoreError, now_millis};

use crate::routes::ApiError;

/// A request id no other form has: random from the process's hasher state.
pub(super) fn fresh_request_id() -> String {
    let word = || RandomState::new().build_hasher().finish();
    format!("form-{:016x}{:016x}", word(), word())
}

/// The same text with the line ends a browser form sends turned into `\n`,
/// so an unchanged text is not an edit.
pub(super) fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Runs `change` once per request id (when the form has one): the id is
/// recorded in the same transaction as the change.
pub(super) async fn apply(
    store: &Store,
    principal: &Principal,
    request_id: Option<&str>,
    fingerprint: &[&[u8]],
    change: impl FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
) -> Result<(), ApiError> {
    let key = match request_id.filter(|id| !id.is_empty()) {
        Some(id) => Some(
            RequestKey::new(principal.user_id, id, fingerprint)
                .map_err(|rejection| ApiError::from(StoreError::from(rejection)))?,
        ),
        None => None,
    };
    let now = now_millis();
    let retention = store.request_retention();
    let outcome = store
        .write(move |tx| {
            request_log::run(tx, key.as_ref(), now, retention, || {
                change(tx)?;
                Ok(Reply::new(200, String::new()))
            })
        })
        .await?;
    match outcome {
        Run::Fresh(_) | Run::Replayed(_) => Ok(()),
    }
}
